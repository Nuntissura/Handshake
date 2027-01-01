use std::collections::{BTreeMap, BTreeSet};

use futures::{stream, StreamExt, TryStreamExt};
use handshake_storage_support::compiled_schema_catalog_entries::declarative_function_name;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};
use surrealdb::types::{
    Array as SurrealArray, Datetime, Object as SurrealObject, RecordId, RecordIdKey, SurrealValue,
    Value as SurrealValueData,
};
use tokio::sync::Mutex;

use super::{
    SurrealAdminContext, SurrealStorage, SurrealStorageConfig, SurrealStorageError, DEFAULT_DATABASE, DEFAULT_NAMESPACE,
};

#[path = "schema_revision166.rs"]
mod revision166;
#[path = "schema_revision168.rs"]
mod revision168;
#[path = "schema_revision169.rs"]
mod revision169;
#[path = "schema_revision170.rs"]
mod revision170;
#[path = "schema_revision171.rs"]
mod revision171_base;

// MT-153. The pre-routing and imported migrations share the same final emission path.
// Keep the original module's historical declarations and receipts unchanged.
mod revision171 {
    pub(super) use super::revision171_base::*;

    pub(super) fn upgrade_statements_after(production: bool, prior: PriorUpgrade<'_>) -> String {
        let mut statements = super::revision171_base::upgrade_statements_after(production, prior);
        super::revision173::append_upgrade(&mut statements);
        statements
    }

    pub(super) fn restore_shared_schema(source: String) -> String {
        // The inverse fragments operate on whole current declarations before the local lists revert.
        let source = super::revision173::restore_shared_schema(source);
        super::revision174::restore_shared_schema(super::revision171_base::restore_shared_schema(source))
    }
}

#[path = "schema_revision172.rs"]
mod revision172;

// MT-153. The revision-173 receipts predate the separate DELETE grants.
mod revision173 {
    use super::*;

    pub(super) const REVISION: i64 = 173;
    const BASE_GENERATED: &str = "b76e7bfacf49a23c7a9108ce6684c249122e78c4633237034d52942c79e9dd20";
    const PRODUCTION_GENERATED: &str =
        "0c05a78dfc63aa0d18f9e4fd9b07c8365ea2a75031f0c3f19be3ef6d58926eb6";
    const PRODUCTION_SOURCE: &str =
        "0e0d4a356bbe90aafc5b29264cc76b357727804638c94b6b36ea755f8d1ad622";
    const BASE_CATALOG: (&str, usize, usize, usize) = (
        "c489f521acb0b184fc9d4ce01eed1593916db0de324c2eef90f373fdfa1dd54d",
        323,
        4148,
        895,
    );
    const PRODUCTION_CATALOG: (&str, usize, usize, usize) = (
        "5599c88b4da721425cf0298750bf3a5b7689429a666024d793b8e98de1d10e22",
        353,
        4749,
        975,
    );

    pub(super) fn receipt_pins(production: bool) -> (&'static str, &'static str, &'static str) {
        if production {
            (
                PRODUCTION_SOURCE,
                PRODUCTION_GENERATED,
                PRODUCTION_CATALOG.0,
            )
        } else {
            (SCHEMA_LINEAGE_SHA256, BASE_GENERATED, BASE_CATALOG.0)
        }
    }

    pub(super) fn recognizes(
        state: &SchemaState,
        production: bool,
        config: &SurrealStorageConfig,
    ) -> bool {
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
        let (info, tables, fields, indexes) = if production {
            PRODUCTION_CATALOG
        } else {
            BASE_CATALOG
        };
        observed.info_fingerprint_sha256 == info
            && observed.tables_defined == tables
            && observed.fields_defined == fields
            && observed.indexes_defined == indexes
    }

    pub(super) fn append_upgrade(statements: &mut String) {
        for (table, _, _) in MT153_DELETE_DELTAS {
            let (start, end) = schema_table_definition_bounds(SCHEMA, table);
            statements.push_str(&SCHEMA[start..end]);
            statements.push('\n');
        }
    }

    pub(super) fn restore_shared_schema(mut source: String) -> String {
        for (_, current, previous) in MT153_DELETE_DELTAS {
            assert!(
                source.matches(current).count() <= 1,
                "duplicate Loom DELETE policy"
            );
            source = source.replacen(current, previous, 1);
        }
        source
    }
}

// MT-121. Revision 174 predates the local ID lists in the workspace-delete predicate.
mod revision174 {
    use super::*;

    pub(super) const REVISION: i64 = 174;
    const BASE_GENERATED: &str = "beaac48d2be45a703c60bfd25d61ae3c07d79f675add8f7f8f935c9a01a81566";
    const PRODUCTION_GENERATED: &str =
        "0176bb1eefca0115846ab7b2e1c3d49ed988daa2490a1c3e8b5d48092024bdc1";
    const PRODUCTION_SOURCE: &str =
        "a7018e8ecca0bcc8c361786aa6018fed1ffc3fc8222b7a59a5b9fa5ed13a69d6";
    const BASE_CATALOG: (&str, usize, usize, usize) = (
        "45f7b97e7559ef11549cb48bc17622056e27c26f4cdc1b3f6108d19bd089fbb5",
        323,
        4148,
        895,
    );
    const PRODUCTION_CATALOG: (&str, usize, usize, usize) = (
        "65f360adf888746c818bf85be8277c0c8ad1b750052bd554c80adad074298efc",
        353,
        4749,
        975,
    );

    pub(super) fn receipt_pins(production: bool) -> (&'static str, &'static str, &'static str) {
        if production {
            (
                PRODUCTION_SOURCE,
                PRODUCTION_GENERATED,
                PRODUCTION_CATALOG.0,
            )
        } else {
            (SCHEMA_LINEAGE_SHA256, BASE_GENERATED, BASE_CATALOG.0)
        }
    }

    pub(super) fn recognizes(
        state: &SchemaState,
        production: bool,
        config: &SurrealStorageConfig,
    ) -> bool {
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
        let (info, tables, fields, indexes) = if production {
            PRODUCTION_CATALOG
        } else {
            BASE_CATALOG
        };
        observed.info_fingerprint_sha256 == info
            && observed.tables_defined == tables
            && observed.fields_defined == fields
            && observed.indexes_defined == indexes
    }

    pub(super) fn restore_shared_schema(mut source: String) -> String {
        source = revision175::restore_shared_schema(source);
        for (binding, previous) in [
            ("$mt121_resource_ids", "$resources.id"),
            ("$mt121_block_ids", "(SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace)"),
            ("$mt121_document_ids", "(SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace)"),
        ] {
            let declaration = format!("LET {binding} = {previous};\n");
            if source.contains(&declaration) {
                source = source.replacen(&declaration, "", 1).replace(binding, previous);
            }
        }
        source
    }
}

// MT-121. Revision 175 used one predicate for grant lookup and eligibility.
mod revision175 {
    use super::*;

    pub(super) const REVISION: i64 = 175;
    const BASE_GENERATED: &str = "4693d8c50e48427939db6197fa130f8b090fc745fc22855343615ed2c69b80a0";
    const PRODUCTION_GENERATED: &str =
        "265c473d4ecf088fd5283841fdf301b5ea58833c2744071e045b926c06791caa";
    const PRODUCTION_SOURCE: &str =
        "6ddf6333a48ef140203997a74be430efc905a500365ddacdb83e15992fc4ccdd";
    const BASE_CATALOG: (&str, usize, usize, usize) = (
        "05073dbd2d7742c5bc36726e1a60d55fef6c222c2c4825ce132cd885e5077757",
        323,
        4148,
        895,
    );
    const PRODUCTION_CATALOG: (&str, usize, usize, usize) = (
        "4ad00cf6ff140654c629025d428882d089500dc9597e019dec4d134935ce9b7a",
        353,
        4749,
        975,
    );

    pub(super) fn receipt_pins(production: bool) -> (&'static str, &'static str, &'static str) {
        if production {
            (
                PRODUCTION_SOURCE,
                PRODUCTION_GENERATED,
                PRODUCTION_CATALOG.0,
            )
        } else {
            (SCHEMA_LINEAGE_SHA256, BASE_GENERATED, BASE_CATALOG.0)
        }
    }

    pub(super) fn recognizes(
        state: &SchemaState,
        production: bool,
        config: &SurrealStorageConfig,
    ) -> bool {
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
        let (info, tables, fields, indexes) = if production {
            PRODUCTION_CATALOG
        } else {
            BASE_CATALOG
        };
        observed.info_fingerprint_sha256 == info
            && observed.tables_defined == tables
            && observed.fields_defined == fields
            && observed.indexes_defined == indexes
    }

    pub(super) fn restore_shared_schema(source: String) -> String {
        const CURRENT: &str = r#"    LET $candidate_rows = SELECT * FROM resource_grants WHERE account_id = $holder_account_id AND principal_id = $holder_principal_id AND access_space_id = $holder_access_space_id AND resource_id = $granted_resource_id;
    LET $grants = $candidate_rows[WHERE status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now())
        AND delegation_chain = $auth.delegation_chain AND capability_ids CONTAINS 'fs.read'
        AND policy_version >= $row.policy_version AND policy_version <= $auth.policy_version];"#;
        const PREVIOUS: &str = r#"    LET $grants = SELECT VALUE id FROM resource_grants WHERE resource_id = $granted_resource_id
        AND account_id = $holder_account_id AND principal_id = $holder_principal_id AND access_space_id = $holder_access_space_id
        AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now())
        AND delegation_chain = $auth.delegation_chain AND capability_ids CONTAINS 'fs.read'
        AND policy_version >= $row.policy_version AND policy_version <= $auth.policy_version;"#;
        source.replacen(CURRENT, PREVIOUS, 1)
    }
}

pub const SCHEMA_VERSION: &str = "wp-kernel-012-surreal-v1";
pub const SCHEMA_REVISION: i64 = 176;

// Enroll these pins only after independent BASE and FINAL engine INFO measurement.
// DX-172-ROW8-BEFORE-AFTER-PERMS-01 re-pin: measured by
// mt139_current_schema_info_pin_matches_fresh_mem_catalog (MT-172 r07 measure-01; previous BASE
// c820cdf1c9f593d6a7850119b505ea811c30a2d9bcd70ff36362f0f25003f134, previous FINAL
// 381ff118e13d8a6ec72a592af809b1268f41f2c07018d9772fb49331df3970d5).
// DX-172-ROW8-SPACE-KEY-CREATE-GATE-01 re-pin: MT-172 r07 measure-02 (previous BASE
// 0b0736c18dd2930eee62818b8897ddb368b827533befcddaa16e01883f2dd201, previous FINAL
// 733ac6ce0fdf120a4a09143b7ef082c0cc72e6247177b73ea071b8542f6bc981).
// Round 3 re-pin: MT-172 r07 measure-03 (previous BASE
// d1aecca9e22f2bcd086b21cd4b157e7bfe46bef27d7047db579592479506cdbc, previous FINAL
// cda59df274413f3a72c5b024b710fa57ccf996b69ed07f08430021ec915cd49e).
// Batch-01 re-pin: MT-172 r07 batch-01 i5 (G02 D1/D2, DX-172-PAYLOAD-BINDING-PAIR-01; BASE unchanged,
// previous FINAL 2155ae2bc964d0e56fc75fa3fa740582b7cc11b3a348bd07ba911c12a1353e94).
// Batch-02 re-pin: MT-172 r07 batch-02 i2 mt139 (CG-23 inner-LET form of
// fn::wp012_model_lane_message_payload_pair; BASE unchanged, previous FINAL
// 0b442bb047f432da243c14899d3c63824863fb96f128ebea3d7634d968860551).
// Closure re-pin: MT-172 r07 batch-02 closure c1 mt139 (DX-172-CLOSURE-CONTEXT-01 FOR-loop form of
// fn::wp012_model_lane_navigation_crdt_dependency and fn::wp012_model_lane_crdt_dependency_access;
// BASE unchanged, previous FINAL 4f40f52fe16cad9c6b9c77407b2a17689d876962f6af7ca4bc758ff373cfb456).
// Batch-04 re-pin: MT-172 r07 batch-04 f1 mt139 (DX-172-WS-SETTINGS-AUTHORITY-02 workspace_settings_authority
// record-user permissions and READONLY tuple; BASE unchanged, previous FINAL
// 2ab05995157ec3059acbfbd64ecc43cde493618268509383e649a07e39c542d9).
// Batch-05 re-pin: MT-172 r07 batch-05 pin2 mt139 (DX-172-LINKED-LEDGER-READ-01 and
// DX-172-GRANT-HOLDER-RESOURCE-READ-01: kernel_event_ledger select branch, protected_resources
// external_resource_id grant-holder branch, two functions; previous BASE
// 9e5c1c3b63bd0d9cd9da72ebeff8879f694d85956e55560e6a15ae87902a9d89, previous FINAL
// 8b445a9ab0e4e2941b3dcc61918200f7f78e107122a9c63e0ae60c6956edeb57).
// Batch-06 re-pin: MT-172 r07 batch-06 p2 mt139 (DX-172-CRDT-OWN-LEDGER-READ-01 kernel_event_ledger branch and
// function, DX-172-ROLE-CREATE-READBACK-01; previous BASE
// 54c4571956eb94493d74f26e5e5e080e9470080bd2d8c7479afc04b54c7c367d, previous FINAL
// c1dd212ec63ec707bb7cc562879c1e62527a9d10344002a8d53ebd09b9a10270).
// Batch-07 re-pin: MT-172 r07 batch-07 f1 mt139 (own-ledger workspace binding, DX-172-CRDT-REVIEWER-RECEIPT-READ-01;
// previous BASE 938d729635e074319dad451d74da3b385ff4414f03277b163ef939f33ada4eee, previous FINAL
// 9b04bb008d1b17b04cb452b52b4c17f67f83793c261f2b4139ef094d8ed141e4).
// Batch-08 re-pin: MT-172 r07 batch-08 f3 mt139 (reviewer read reverted, role-create readback workspace binding;
// previous BASE b36c15901f7bbb33eb257423afddd7567dbaf4d57b1e20b0999723741b636c80, previous FINAL
// a7aa05607a861672ef86b09ae4f103fedb8408fd96ea432f685d2c50dd1bb539).
// Batch-09 re-pin: MT-172 r07 batch-09 mt139 (DX-172-NAV-PAYLOAD-HASH-01, production model-lane payload_hash;
// BASE unchanged 6d1a79227a941f2934ecd441bf37ffc2516f62529cecdca531aab14391c7f71f, previous FINAL
// a9437477b0be4514c775d9531d68909cf675d11b4f91c092182db6f6b06f00da).
// Batch-14 re-pin: MT-172 r07 batch-14 mt139/m5 (recovery_event navigation input NONE error code; checkpoint fence relocation, cloud checkpoint membership, recovery_event and checkpoint receipt read admission, MT-172.json#host_lead_decision_20261216_statement_context_fence
// amendment checkpoint_fence_relocation; host-lead-authorized source_read lease read in
// fn::wp012_model_lane_crdt_lease_access through fn::wp012_model_lane_crdt_dependency_access, and the
// host-lead-authorized recovery_event receipt branch in fn::wp012_model_lane_receipt,
// MT-172.json#host_lead_decision_20261216_recovery_event_ledger_branch; previous BASE
// 6d1a79227a941f2934ecd441bf37ffc2516f62529cecdca531aab14391c7f71f, previous FINAL
// e44177590110e2dfa996f3d11e93530cf6fe4c2abb5b750abd0be6049f783626; production Atelier catalog unchanged).
// MT-172 R51 re-pin, PROJECTED from captured INFO rows and parser output, NOT MEASURED by the engine: kernel_event_ledger recovery receipt branch
// (BASE and FINAL); fn::wp012_model_lane_original_grant and fn::wp012_model_lane_crdt_lease_access (FINAL). previous BASE
// ce04be18e14579138bd140ef85cd495b3b6ccd373df3580d7b4e0e2b2d9f6a0e, previous FINAL
// 5579cea1a2849e031e9fd75c471f9a16f8eab7ad0fa0956af5b45d82f48a75fd; counts unchanged.
// MT-172 R52 re-pin, PROJECTED from captured INFO rows and parser output, NOT MEASURED by the engine; previous eb59ac2223b862fb8a76d540cc439286e718b653cd0be77a43b684db6827645b.
// MT-172 R52 re-pin, PROJECTED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 13be7fca0b43f26916e7718d46c9e2cf5c080c187e86a1e86ec55bfd89857030.
// MT-172 R52 re-pin, CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine: three purposes in authority_purpose of model_lane_context_coordination; previous 7f02c9b001d1d823dbc16eed2e811b5295bcc1f2b856774f2d64af543c583276.
// MT-172 R52 re-pin, CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine: fn::wp012_profile_admission_current_head and fn::wp012_lane_cut_off; previous 6617bf8336d361d90af27f3daf816af8166a713f677a9646c3dbe9be00b42782.
// MT-172 R52 re-pin (body of fn::mt109_session_row_live), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 3b7c9fc3c97f70399c7fd0b4ada018cdee3039cc965bf60d313e88c2ca826637.
// MT-172 lanes-10 a delegated login judges its own lineage with the rights of the rule, CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous d85eba2ed2ceb96400173371533d2fcc8b20f76d818a25c0f25ace58e8af23af.
// A repeated approval finds the stored one (MT-172 lanes-15), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous b1ee454fa4ecabdc619aa5fe2cdbe390c1cda24bc687b73504e75b1d44e9bd0c.
// Altered checkpoints and repeated designations (MT-172 lanes-17), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 8e187a5a5fd87ebcb764122f75b324008c463cba47db921e1412a1c5fbbbe3d6.
// Naming a validator (MT-172 lanes-23), CALCULATED, NOT MEASURED by an engine: fn::wp012_validator_association_snapshot. Previous af133841.
// A lookup checks only the run of the row (MT-172 lanes-29), CALCULATED, NOT MEASURED by an engine: fn::wp012_model_lane_navigation_selector. Previous dbb3554e.
// The ledger entry of an approval is found (MT-172 lanes-36), CALCULATED, NOT MEASURED by an engine: fn::wp012_promotion_receipt. Previous 07b2499b.
// Revision 173 measured by the MT-153 R08 engine capture. Revision 172 retains its own pins.
const ROUTING_SUCCESSOR_PRODUCTION_INFO: Option<(&str, usize, usize)> = Some((
    "1bb359cfb0a83cb3e9ea823ecac80484fb72fd896644a1e3c40af017113f02dc",
    4749,
    975,
));
// MT-172 R52 re-pin, PROJECTED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 650260ea958d4a4f6758f1776636b48bf50c442d41923256486e44fbee7d7c7b.
// MT-172 R52 re-pin, PROJECTED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 60c6f110bbbf74dc284611fa92be80cd6fbcd6d78d36b8c6256737d3732d7dab.
// MT-172 R52 re-pin (body of fn::mt109_session_row_live), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 68932805ba806629c7204bb05e6cc93e47f72e0289fd0ed5d9ac9c4e1e3bdca5.
// MT-172 lanes-10 a delegated login judges its own lineage with the rights of the rule, CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 473aee6870e67288c96066e48b811cbed0fc9dbf34f05e27cffa742c7ab49c20.
// Altered checkpoints and repeated designations (MT-172 lanes-17), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous b97481e13e66a9257bff2ecada642911e4645b1352dda7c1382689c560764752.
// Revision 173 measured by the MT-153 R08 engine capture. Revision 172 retains its own pins.
const ROUTING_SUCCESSOR_BASE_INFO: Option<&str> =
    Some("39c17668b58bc9728a8e7acaa5aeaae0876b348517e903d20c571b1a3782daff");
const PRE_MEMBER_PASSWORD_POLICY_REVISION: i64 = 167;
const PRE_MEMBER_PASSWORD_POLICY_BASE_GENERATED: &str =
    "6f6e4a5bd5dad4b856e355233dcf435c4febce3e1da7a70b87587f2a1ddd6c43";
const PRE_MEMBER_PASSWORD_POLICY_BASE_INFO: &str =
    "1ee5422cc9dba8b758f634b923c4b5b33b89d3453aaa99cf6ad2b546e103cd92";
const PRE_MEMBER_PASSWORD_POLICY_PRODUCTION_SOURCE: &str =
    "0e6d38b172acc667b2c04a1f1d0612605b05446cad1b1454f327768a49dce381";
const PRE_MEMBER_PASSWORD_POLICY_PRODUCTION_GENERATED: &str =
    "4d01fc27bf5e509dfde093db79070ae77a9acbedbcf3dc37cfea0dcbbdd63da1";
const PRE_MEMBER_PASSWORD_POLICY_PRODUCTION_INFO: (&str, usize, usize) =
    ("6feddacdcc766afe31855046c08efd743ccfd7b6a4a7eaf7be4841164436fcaf", 4570, 936);
const PRE_ROUTING_REVISION: i64 = 166;
const PRE_ROUTING_BASE_GENERATED: &str = "c6ead3a5410f93d9fbed16999c0653887560394579ffc0e67b06d2e17eb35ff4";
const PRE_ROUTING_BASE_CATALOG: &str = "98a95b84422fe742f13b76c4900ce6c0edb4cbadfa2bce22cad9bc7e3c78d067";
const PRE_ROUTING_PRODUCTION_GENERATED: &str = "502f43c6c647d5200c84cc2409e9196d747d6a11beefb42795bcf05478a54eb2";
const PRE_ROUTING_PRODUCTION_SOURCE: &str = "f3e4b988af8c5e5b36b0f99b221d04f002a28a66b80abab2fb3d9f3d05a7f2a0";
const PRE_ROUTING_PRODUCTION_CATALOG: &str = "2c1e44ec5441aad17ed529b0f65ce203f90bfb0c041a08cc667d8cec3686ca7c";

// Exact revision-165 predecessor. Source/catalog provenance reconciles with the
// independently measured BASE and FINAL catalogs in schema-measure-current-10.log.
const PRE_MEMBER_ENROLLMENT_REVISION: i64 = 165;
const PRE_MEMBER_BASE_GENERATED_SHA256: &str = "e87ef6a18335d959d931a04a6725aac8c5e8e1a9784a04e31f6eeec3cfdbb352";
const PRE_MEMBER_BASE_CATALOG_SHA256: &str = "a5e6b2232f86120dd5c1b52feef6c42683febd87ef6f3bb24a115cc791f8297e";
const PRE_MEMBER_BASE_INFO_SHA256: &str = "fdc2e9b5ca5a0528dbead4dda761afc8d00f9e182cb3f9d532ad37d4f40c30d9";
const PRE_MEMBER_PRODUCTION_GENERATED_SHA256: &str = "0577a316fae35ac6ff6681d4e5f1388f598a5e29caa700506688d4184572fab1";
const PRE_MEMBER_PRODUCTION_SOURCE_SHA256: &str = "bccaa4934b18ffed0f38185d832ab1e4e4ea38a140c4d4e29032f851c063e375";
const PRE_MEMBER_PRODUCTION_CATALOG_SHA256: &str = "0b815d25caf3674451f1bdf1756ddc754650a8a6d6106aa0cc5195bc7fb4c336";
const PRE_MEMBER_PRODUCTION_INFO_SHA256: &str = "965b07b820ea16cd9854144f39fbbeb251fe5d2810d19ecc6dea966beca1d27c";
const PRE_MEMBER_PRODUCTION_FIELDS: usize = 4470;
const PRE_MEMBER_PRODUCTION_INDEXES: usize = 930;



const PRE_ARGUS_RECEIPT_REVISION: i64 = 164;
const PRE_ARGUS_RECEIPT_GENERATED_SHA256: &str =
    "7daf5f03b36d6792575bbc40e3775f901182d975946a4b5fd14f2912c7979fd8";
const PRE_ARGUS_RECEIPT_CATALOG_SHA256: &str =
    "df6e8ffaf451c5b6583483c3e6067c616d7a8e7ffcf30eb20b8879ff883fbff4";
const PRE_ARGUS_RECEIPT_INFO_SHA256: &str =
    "332526eb4d84ff4eb2cc1d1ed2e2ce3b334008c9a5c77335d7e355637fb6f994";
const PRE_ARGUS_PRODUCTION_GENERATED_SHA256: &str =
    "308b15ff13ac06160b00c9756fba69bd306adbfb2360bebe0da2433a928494b4";
const PRE_ARGUS_PRODUCTION_SOURCE_SHA256: &str =
    "e76f494462a191a86c9a8df9597bdda6cdbf77f808a87d42f6b125cf2039eb47";
const PRE_ARGUS_PRODUCTION_CATALOG_SHA256: &str =
    "7f79f7fe6e3da1c4284b2c18e8908c6fb685b030d1822a114ebc1e2f88e827ff";
const PRE_ARGUS_PRODUCTION_INFO_SHA256: &str =
    "207c9f797ea2f6003f9b803a800f4f06ba3fac4558cb45bca1787c304a4f1e8a";
const PRE_ARGUS_PRODUCTION_FIELDS: usize = 4357;
const PRE_ARGUS_PRODUCTION_INDEXES: usize = 923;

/// Exact accepted revision-163 catalog before the MT-168 bare-key workspace-delete repair.
const PRE_MT168_LOOKUP_REVISION: i64 = 163;
const PRE_MT168_LOOKUP_GENERATED_SHA256: &str =
    "50394566996175d7397b6cc7a9233085195d9634db88238c811360b94924bc23";
const PRE_MT168_LOOKUP_INFO_SHA256: &str =
    "14da8ab1211e4805f243e7a6dbe012a45a40df84928b395f8c71e73e6f881976";
/// Exact revision-162 state measured before MT-170 identity and revision-163 changes.
const PRE_MT170_IDENTITY_REVISION: i64 = 162;
const PRE_MT170_IDENTITY_GENERATED_SHA256: &str =
    "a0b177fe32c68a5b17813dede906f83877241532c3c8996e2a3c3fd124c6fbb5";
const PRE_MT170_IDENTITY_INFO_SHA256: &str =
    "f7b1f5f7ae76a3b1c60713832c11f856fcdb83d72fddbf6336a1abbb708c524d";
/// Exact revision-161 catalog before MT-164 rewrote the five grant/access functions to resolve the
/// protected resource first (indexed grant lookup; allow/deny semantics unchanged). Its generated
/// and INFO pins are the revision-161 current pins at 4e7b14ba.
const PRE_INDEXED_GRANT_REVISION: i64 = 161;
const PRE_INDEXED_GRANT_GENERATED_SHA256: &str =
    "009ee238f7935479a9c507f8b1e8cc59ef306dd80765b8e74bc9665909d7a3f2";
const PRE_INDEXED_GRANT_INFO_SHA256: &str =
    "99a02cba2ef3a195bb49013d86a19e20e02e58a05363b39c46ddda4ebacc0c9a";
/// The MT-164 grant/access functions, in schema order; every upgrade re-emits them from [`SCHEMA`].
const INDEXED_GRANT_FUNCTIONS: [&str; 5] = [
    "mt109_has_grant",
    "mt109_has_workspace_access",
    "mt109_source_read",
    "mt120_document_access",
    "mt120_loom_block_access",
];
/// MT-166 statements re-emitted with the MT-164 functions (revision 162, unreleased): the
/// index-bound protected_resources select-grant helper and the flattened ledger access check.
const MT166_GRANT_FUNCTIONS: [&str; 2] = ["mt166_resource_select_grant", "mt109_ledger_access"];
const PRE_DOCUMENT_GRANT_REVISION: i64 = 160;
const PRE_DOCUMENT_GRANT_GENERATED_SHA256: &str =
    "fac15c07121d32df355b960e26df51026e1fac09689db2b7c44fbcf5d508c584";
const PRE_DOCUMENT_GRANT_INFO_SHA256: &str =
    "bdd0242dc7ccaf392239ec162264433b928db37bfdaf4f0380559bd177d144a2";

/// Exact revision-159 catalog before standalone LoomBlock update authorization.
const PRE_STANDALONE_LOOM_UPDATE_REVISION: i64 = 159;
const PRE_STANDALONE_LOOM_UPDATE_GENERATED_SHA256: &str =
    "d7cf6adbe590a6807a7ee495cd320add2dada1588d02c7bb90d91c6022abe178";
const PRE_STANDALONE_LOOM_UPDATE_INFO_SHA256: &str =
    "ef2a6a96a6a869b6bb39cbc3abc2b30491535c73cd36b5fb8f97d6f0bc8ee610";
/// Exact revision-158 catalog observed before the Canvas receipt visibility correction.
const PRE_CANVAS_RECEIPT_REVISION: i64 = 158;
const PRE_CANVAS_RECEIPT_GENERATED_SHA256: &str =
    "6dc618075e25af5ae13d61b7914ab07799c5142e9db479cc86016c864de59899";
const PRE_CANVAS_RECEIPT_INFO_SHA256: &str =
    "2d2f73504c6dc9efec83497ee7faa4b914fee19398540dbf93bda62fd0ef1b76";
const PRE_ACCOUNT_SETUP_REVISION: i64 = 157;
const PRE_ACCOUNT_SETUP_GENERATED_SHA256: &str =
    "e9a08258c5c0d86bfff6e4dcbdc4b086e0dafd4fa9eaec8735026c37088bcad1";
const PRE_ACCOUNT_SETUP_INFO_SHA256: &str =
    "e2a125fd980b463ac63fb857acd919786031d9dc04ce0d88bf9663ae0824944f";
const AUTHORITY_NONCE_EVENT_STATEMENTS: &str = r#"-- MT109_AUTHORITY_NONCE_EVENT_BEGIN
DEFINE EVENT OVERWRITE mt109_local_account_authorization_touch ON TABLE local_accounts
WHEN $event = 'UPDATE' AND $auth != NONE
THEN {
    IF $after.authorization_touch_nonce != ($before.authorization_touch_nonce ?? 0) + 1
        OR $before.account_key != $after.account_key
        OR $before.account_role != $after.account_role
        OR $before.status != $after.status
        OR $before.revocation_epoch != $after.revocation_epoch
        OR $before.policy_version != $after.policy_version
        OR $before.created_at != $after.created_at
        OR $before.updated_at != $after.updated_at
        OR $before.password_verifier != $after.password_verifier {
        THROW 'HSK-403-PROTECTED-RESOURCE';
    };
};
DEFINE EVENT OVERWRITE mt109_principal_authorization_touch ON TABLE principals
WHEN $event = 'UPDATE' AND $auth != NONE
THEN {
    IF $after.authorization_touch_nonce != ($before.authorization_touch_nonce ?? 0) + 1
        OR $before.principal_key != $after.principal_key
        OR $before.account_id != $after.account_id
        OR $before.principal_kind != $after.principal_kind
        OR $before.actor_kind != $after.actor_kind
        OR $before.actor_id != $after.actor_id
        OR $before.capability_profile_id != $after.capability_profile_id
        OR $before.delegated_capabilities != $after.delegated_capabilities
        OR $before.status != $after.status
        OR $before.revocation_epoch != $after.revocation_epoch
        OR $before.policy_version != $after.policy_version
        OR $before.created_at != $after.created_at
        OR $before.updated_at != $after.updated_at {
        THROW 'HSK-403-PROTECTED-RESOURCE';
    };
};
DEFINE EVENT OVERWRITE mt109_access_space_authorization_touch ON TABLE access_spaces
WHEN $event = 'UPDATE' AND $auth != NONE
THEN {
    IF $after.authorization_touch_nonce != ($before.authorization_touch_nonce ?? 0) + 1
        OR $before.space_key != $after.space_key
        OR $before.account_id != $after.account_id
        OR $before.name != $after.name
        OR $before.status != $after.status
        OR $before.revocation_epoch != $after.revocation_epoch
        OR $before.policy_version != $after.policy_version
        OR $before.created_at != $after.created_at
        OR $before.updated_at != $after.updated_at {
        THROW 'HSK-403-PROTECTED-RESOURCE';
    };
};
DEFINE EVENT OVERWRITE mt109_authenticated_session_authorization_touch ON TABLE authenticated_sessions
WHEN $event = 'UPDATE' AND $auth != NONE
THEN {
    IF $after.authorization_touch_nonce != ($before.authorization_touch_nonce ?? 0) + 1
        OR $before.account_id != $after.account_id
        OR $before.principal_id != $after.principal_id
        OR $before.access_space_id != $after.access_space_id
        OR $before.token_hash != $after.token_hash
        OR $before.channel_binding_hash != $after.channel_binding_hash
        OR $before.authentication_strength != $after.authentication_strength
        OR $before.delegated_capabilities != $after.delegated_capabilities
        OR $before.delegation_chain != $after.delegation_chain
        OR $before.account_revocation_epoch != $after.account_revocation_epoch
        OR $before.principal_revocation_epoch != $after.principal_revocation_epoch
        OR $before.space_revocation_epoch != $after.space_revocation_epoch
        OR $before.policy_version != $after.policy_version
        OR $before.issued_at != $after.issued_at
        OR $before.expires_at != $after.expires_at
        OR $before.revoked_at != $after.revoked_at {
        THROW 'HSK-403-PROTECTED-RESOURCE';
    };
};
DEFINE EVENT OVERWRITE mt109_protected_resource_authorization_touch ON TABLE protected_resources
WHEN $event = 'UPDATE' AND $auth != NONE
THEN {
    IF $after.authorization_touch_nonce != ($before.authorization_touch_nonce ?? 0) + 1
        OR $before.resource_kind != $after.resource_kind
        OR $before.external_resource_id != $after.external_resource_id
        OR $before.owner_account_id != $after.owner_account_id
        OR $before.created_by_principal_id != $after.created_by_principal_id
        OR $before.created_in_session_id != $after.created_in_session_id
        OR $before.access_space_id != $after.access_space_id
        OR $before.parent_resource_id != $after.parent_resource_id
        OR $before.schema_version != $after.schema_version
        OR $before.lifecycle_state != $after.lifecycle_state
        OR $before.policy_version != $after.policy_version
        OR $before.classification != $after.classification
        OR $before.storage_locator_hash != $after.storage_locator_hash
        OR $before.created_at != $after.created_at
        OR $before.updated_at != $after.updated_at
        OR $before.creator_grant_id != $after.creator_grant_id {
        THROW 'HSK-403-PROTECTED-RESOURCE';
    };
};
DEFINE EVENT OVERWRITE mt109_resource_grant_authorization_touch ON TABLE resource_grants
WHEN $event = 'UPDATE' AND $auth != NONE
THEN {
    IF $after.authorization_touch_nonce != ($before.authorization_touch_nonce ?? 0) + 1
        OR $before.account_id != $after.account_id
        OR $before.principal_id != $after.principal_id
        OR $before.access_space_id != $after.access_space_id
        OR $before.resource_id != $after.resource_id
        OR $before.actions != $after.actions
        OR $before.capability_ids != $after.capability_ids
        OR $before.delegation_chain != $after.delegation_chain
        OR $before.status != $after.status
        OR $before.grant_version != $after.grant_version
        OR $before.policy_version != $after.policy_version
        OR $before.expires_at != $after.expires_at
        OR $before.revoked_at != $after.revoked_at
        OR $before.created_at != $after.created_at
        OR $before.updated_at != $after.updated_at {
        THROW 'HSK-403-PROTECTED-RESOURCE';
    };
};
-- MT109_AUTHORITY_NONCE_EVENT_END
"#;
const AUTHORITY_NONCE_IMMUTABLE_FIELDS: &[(&str, &[&str])] = &[
    (
        "local_accounts",
        &[
            "account_key",
            "account_role",
            "status",
            "revocation_epoch",
            "policy_version",
            "created_at",
            "updated_at",
            "password_verifier",
        ],
    ),
    (
        "principals",
        &[
            "principal_key",
            "account_id",
            "principal_kind",
            "actor_kind",
            "actor_id",
            "capability_profile_id",
            "delegated_capabilities",
            "status",
            "revocation_epoch",
            "policy_version",
            "created_at",
            "updated_at",
        ],
    ),
    (
        "access_spaces",
        &[
            "space_key",
            "account_id",
            "name",
            "status",
            "revocation_epoch",
            "policy_version",
            "created_at",
            "updated_at",
        ],
    ),
    (
        "authenticated_sessions",
        &[
            "account_id",
            "principal_id",
            "access_space_id",
            "token_hash",
            "channel_binding_hash",
            "authentication_strength",
            "delegated_capabilities",
            "delegation_chain",
            "account_revocation_epoch",
            "principal_revocation_epoch",
            "space_revocation_epoch",
            "policy_version",
            "issued_at",
            "expires_at",
            "revoked_at",
        ],
    ),
    (
        "protected_resources",
        &[
            "resource_kind",
            "external_resource_id",
            "owner_account_id",
            "created_by_principal_id",
            "created_in_session_id",
            "access_space_id",
            "parent_resource_id",
            "schema_version",
            "lifecycle_state",
            "policy_version",
            "classification",
            "storage_locator_hash",
            "created_at",
            "updated_at",
            "creator_grant_id",
        ],
    ),
    (
        "resource_grants",
        &[
            "account_id",
            "principal_id",
            "access_space_id",
            "resource_id",
            "actions",
            "capability_ids",
            "delegation_chain",
            "status",
            "grant_version",
            "policy_version",
            "expires_at",
            "revoked_at",
            "created_at",
            "updated_at",
        ],
    ),
];
const MT120_RECORD_USER_UPDATE_GUARD_TABLES: &[&str] = &[
    "knowledge_source_roots",
    "knowledge_sources",
    "knowledge_index_runs",
    "knowledge_entities",
    "knowledge_edges",
    "knowledge_ingestion_repair_queue",
    "knowledge_code_files",
    "knowledge_code_repair_queue",
    "knowledge_rich_documents",
    "knowledge_rich_document_title_anchors",
    "knowledge_document_embeds",
    "knowledge_workbench_layout_states",
    "knowledge_workspace_settings_states",
    "knowledge_workspace_search_bookmark_states",
];
const MT120_RECORD_USER_UPDATE_GUARD_RESTORATIONS: &[(&str, &str, &str)] = &[
    ("knowledge_source_roots", "FOR update WHERE created_in_session_id != NONE AND created_in_session_id.account_id = $auth.account_id AND created_in_session_id.access_space_id = $auth.access_space_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'memory.propose')", "FOR update WHERE created_in_session_id != NONE AND created_in_session_id.account_id = $auth.account_id AND created_in_session_id.access_space_id = $auth.access_space_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'memory.propose') AND $before.workspace_id = $after.workspace_id AND $before.root_id = $after.root_id AND $before.repo_relative_path = $after.repo_relative_path"),
    ("knowledge_sources", "FOR update WHERE fn::mt109_has_grant('knowledge_source', source_id, 'update', 'memory.propose')", "FOR update WHERE fn::mt109_has_grant('knowledge_source', source_id, 'update', 'memory.propose') AND $before.source_id = $after.source_id AND $before.workspace_id = $after.workspace_id AND $before.root_id = $after.root_id AND $before.source_kind = $after.source_kind AND $before.relative_path = $after.relative_path"),
    ("knowledge_index_runs", "FOR update WHERE fn::mt120_index_run_access($this, true)", "FOR update WHERE fn::mt120_index_run_access($before, true) AND fn::mt120_index_run_access($after, true) AND $before.workspace_id = $after.workspace_id AND $before.root_id = $after.root_id AND $before.actor_id = $after.actor_id AND $before.actor_kind = $after.actor_kind AND $before.start_receipt_event_id = $after.start_receipt_event_id"),
    ("knowledge_entities", "FOR update WHERE fn::mt120_entity_write(id, primary_source_id, workspace_id)", "FOR update WHERE fn::mt120_entity_write(id, primary_source_id, workspace_id) AND fn::mt120_entity_write($before.id, $before.primary_source_id, $before.workspace_id) AND $before.workspace_id = $after.workspace_id AND $before.entity_kind = $after.entity_kind AND $before.entity_key = $after.entity_key"),
    ("knowledge_edges", "FOR update WHERE fn::mt120_edge_write(id, source_entity_id, target_entity_id, workspace_id)", "FOR update WHERE fn::mt120_edge_write(id, source_entity_id, target_entity_id, workspace_id) AND $before.workspace_id = $after.workspace_id AND $before.source_entity_id = $after.source_entity_id AND $before.target_entity_id = $after.target_entity_id AND $before.relationship_id = $after.relationship_id"),
    ("knowledge_ingestion_repair_queue", "FOR update WHERE fn::mt120_index_source_write(source_id, workspace_id)", "FOR update WHERE fn::mt120_index_source_write(source_id, workspace_id) AND $before.workspace_id = $after.workspace_id AND $before.source_id = $after.source_id"),
    ("knowledge_code_files", "FOR update WHERE fn::mt109_has_grant('knowledge_code_file', code_file_id, 'update', 'memory.propose')", "FOR update WHERE fn::mt109_has_grant('knowledge_code_file', code_file_id, 'update', 'memory.propose') AND $before.code_file_id = $after.code_file_id AND $before.workspace_id = $after.workspace_id AND $before.source_id = $after.source_id"),
    ("knowledge_code_repair_queue", "FOR update WHERE fn::mt120_index_source_write(source_id, workspace_id)", "FOR update WHERE fn::mt120_index_source_write(source_id, workspace_id) AND $before.workspace_id = $after.workspace_id AND $before.source_id = $after.source_id"),
    ("knowledge_rich_documents", "FOR update WHERE fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_document_delete(rich_document_id, record::id(workspace_id))", "FOR update WHERE (fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write') AND $before.deleted_at = NONE AND $after.deleted_at = NONE AND $before.deleted_receipt_event_id = $after.deleted_receipt_event_id) OR (fn::mt120_document_delete(rich_document_id, record::id(workspace_id)) AND $before.deleted_at = NONE AND $after.deleted_at != NONE AND $after.deleted_receipt_event_id != NONE AND $after.deleted_receipt_event_id.event_type = 'KNOWLEDGE_RICH_DOCUMENT_DELETED' AND $after.deleted_receipt_event_id.aggregate_id = rich_document_id AND $after.deleted_receipt_event_id.authority_session_id = $auth.id AND array::len($after.projection_refs) = array::len($before.projection_refs) + 1 AND array::slice($after.projection_refs, 0, array::len($before.projection_refs)) = $before.projection_refs AND $before.rich_document_id = $after.rich_document_id AND $before.workspace_id = $after.workspace_id AND $before.document_id = $after.document_id AND $before.title = $after.title AND $before.schema_version = $after.schema_version AND $before.doc_version = $after.doc_version AND $before.content_json = $after.content_json AND $before.content_sha256 = $after.content_sha256 AND $before.crdt_document_id = $after.crdt_document_id AND $before.crdt_snapshot_id = $after.crdt_snapshot_id AND $before.promotion_receipt_event_id = $after.promotion_receipt_event_id AND $before.project_ref = $after.project_ref AND $before.folder_ref = $after.folder_ref AND $before.authority_label = $after.authority_label AND $before.owner_actor_kind = $after.owner_actor_kind AND $before.owner_actor_id = $after.owner_actor_id AND $before.created_at = $after.created_at AND $before.created_in_session_id = $after.created_in_session_id)"),
    ("knowledge_rich_document_title_anchors", "FOR update WHERE (fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'delete', 'fs.write'))", "FOR update WHERE (fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'delete', 'fs.write')) AND $before.workspace_id = $after.workspace_id AND $before.title_key = $after.title_key AND $before.anchor_key = $after.anchor_key"),
    ("knowledge_document_embeds", "FOR update WHERE rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'update', 'fs.write')", "FOR update WHERE rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'update', 'fs.write') AND $before.rich_document_id = $after.rich_document_id"),
    ("knowledge_workbench_layout_states", "FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')", "FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') AND $before.workspace_id = $after.workspace_id"),
    ("knowledge_workspace_settings_states", "FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')", "FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') AND $before.workspace_id = $after.workspace_id"),
    ("knowledge_workspace_search_bookmark_states", "FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')", "FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') AND $before.workspace_id = $after.workspace_id"),
];
const LOCAL_ACCOUNT_SETUP_STATEMENTS: &str = r#"-- LOCAL_ACCOUNT_SETUP_BEGIN
DEFINE FIELD OVERWRITE password_verifier ON TABLE local_accounts TYPE option<string> PERMISSIONS NONE;
DEFINE TABLE OVERWRITE local_account_setup TYPE NORMAL SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE account_id ON TABLE local_account_setup TYPE record<local_accounts>;
DEFINE FIELD OVERWRITE principal_id ON TABLE local_account_setup TYPE record<principals>;
DEFINE FIELD OVERWRITE access_space_id ON TABLE local_account_setup TYPE record<access_spaces>;
DEFINE FIELD OVERWRITE created_at ON TABLE local_account_setup TYPE datetime;
-- LOCAL_ACCOUNT_SETUP_END
"#;

const MT120_DOCUMENT_ACCESS_BLOCK: &str = r#"-- MT120_DOCUMENT_ACCESS_BEGIN
DEFINE FUNCTION OVERWRITE fn::mt120_document_access($document: string, $workspace: string, $action: string, $capability: string) {
    RETURN fn::mt109_has_grant('rich_document', $document, $action, $capability)
        AND fn::mt109_has_workspace_access($workspace, 'read', 'fs.read')
        AND array::len((SELECT id FROM resource_grants
            WHERE status = 'active' AND revoked_at = NONE
              AND (expires_at = NONE OR expires_at > time::now())
              AND account_id = $auth.account_id AND principal_id = $auth.principal_id
              AND access_space_id = $auth.access_space_id
              AND resource_id.resource_kind = 'rich_document' AND resource_id.external_resource_id = $document
              AND resource_id.lifecycle_state = 'active' AND resource_id.owner_account_id = $auth.account_id
              AND resource_id.access_space_id = $auth.access_space_id AND resource_id.created_by_principal_id.status = 'enabled'
              AND resource_id.parent_resource_id.resource_kind = 'workspace'
              AND resource_id.parent_resource_id.external_resource_id = $workspace
              AND resource_id.parent_resource_id.lifecycle_state = 'active'
              AND resource_id.parent_resource_id.owner_account_id = $auth.account_id
              AND resource_id.parent_resource_id.access_space_id = $auth.access_space_id
              AND resource_id.parent_resource_id.created_by_principal_id.status = 'enabled'
              AND actions CONTAINS $action AND capability_ids CONTAINS $capability
              AND delegation_chain = $auth.delegation_chain)) > 0;
};
DEFINE FUNCTION OVERWRITE fn::mt120_loom_block_access($block: string, $workspace: string, $action: string, $capability: string) {
    RETURN fn::mt109_has_grant('loom_block', $block, $action, $capability)
        AND fn::mt109_has_workspace_access($workspace, 'read', 'fs.read')
        AND array::len((SELECT id FROM resource_grants
            WHERE status = 'active' AND revoked_at = NONE
              AND (expires_at = NONE OR expires_at > time::now())
              AND account_id = $auth.account_id AND principal_id = $auth.principal_id
              AND access_space_id = $auth.access_space_id
              AND resource_id.resource_kind = 'loom_block' AND resource_id.external_resource_id = $block
              AND resource_id.lifecycle_state = 'active' AND resource_id.owner_account_id = $auth.account_id
              AND resource_id.access_space_id = $auth.access_space_id AND resource_id.created_by_principal_id.status = 'enabled'
              AND resource_id.parent_resource_id.resource_kind = 'workspace'
              AND resource_id.parent_resource_id.external_resource_id = $workspace
              AND resource_id.parent_resource_id.lifecycle_state = 'active'
              AND resource_id.parent_resource_id.owner_account_id = $auth.account_id
              AND resource_id.parent_resource_id.access_space_id = $auth.access_space_id
              AND resource_id.parent_resource_id.created_by_principal_id.status = 'enabled'
              AND actions CONTAINS $action AND capability_ids CONTAINS $capability
              AND delegation_chain = $auth.delegation_chain)) > 0;
};
DEFINE FUNCTION OVERWRITE fn::mt120_loom_endpoint_access($block: option<record<loom_blocks>>, $workspace: string, $action: string, $capability: string) {
    IF $block = NONE OR $block.workspace_id != type::record('workspaces', $workspace) { RETURN false; };
    IF $block.source_rich_document_id = NONE {
        RETURN fn::mt120_loom_block_access(record::id($block), $workspace, $action, $capability);
    };
    RETURN record::id($block.source_rich_document_id) = record::id($block)
        AND fn::mt120_document_access(record::id($block), $workspace, $action, $capability);
};
DEFINE FUNCTION OVERWRITE fn::mt120_loom_receipt($resource: option<record<protected_resources>>, $session: option<record<authenticated_sessions>>, $capability: option<string>, $action: option<string>, $wsids: array<string>, $event: string, $source: string, $aggregate: string, $aggregate_id: string, $payload: object, $actor_kind: string, $actor_id: string, $write: bool) {
    IF !fn::mt109_live_session() OR $resource = NONE OR $session = NONE
        OR array::len($wsids) != 1 OR $payload.workspace_id != $wsids[0]
        OR $resource.owner_account_id != $auth.account_id OR $resource.access_space_id != $auth.access_space_id
        OR $actor_kind != $session.principal_id.actor_kind OR $actor_id != $session.principal_id.actor_id { RETURN false; };
    IF $resource.resource_kind = 'workspace' AND $resource.external_resource_id = $wsids[0]
        AND $capability = 'fs.write' AND $action = 'create'
        AND (($event = 'KNOWLEDGE_LOOM_BLOCK_INDEXED'
              AND $source = 'loom_block_knowledge_bridge' AND $aggregate = 'knowledge_loom_block'
              AND $aggregate_id = $payload.entity_id AND $payload.type = 'knowledge_loom_block_indexed'
              AND $payload.block_id != NONE AND $payload.content_type IN ['note', 'file', 'annotated_file', 'tag_hub', 'journal', 'canvas']
              AND type::record('loom_blocks', $payload.block_id).workspace_id = type::record('workspaces', $wsids[0])
              AND type::record('loom_blocks', $payload.block_id).created_in_session_id = $session)
             OR ($event = 'KNOWLEDGE_LOOM_CANVAS_BOARD_RECORDED'
                 AND $source = 'loom_canvas_board' AND $aggregate = 'loom_canvas_board'
                 AND $aggregate_id = $payload.block_id AND $payload.type = 'knowledge_loom_canvas_board_recorded'
                 AND $payload.op = 'create' AND type::record('loom_blocks', $payload.block_id).workspace_id = type::record('workspaces', $wsids[0])
                 AND type::record('loom_blocks', $payload.block_id).content_type = 'canvas'
                 AND type::record('loom_blocks', $payload.block_id).created_in_session_id = $session)) {
        RETURN ($write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)
                AND fn::mt109_has_workspace_access($wsids[0], 'create', 'fs.write'))
            OR (!$write AND fn::mt120_loom_block_access($payload.block_id, $wsids[0], 'read', 'fs.read'));
    };
    IF $resource.resource_kind = 'loom_block' AND $resource.external_resource_id = $payload.block_id
        AND $capability = 'fs.write' AND $action = 'update'
        AND $event = 'KNOWLEDGE_LOOM_BLOCK_MUTATED' AND $source = 'loom_block' AND $aggregate = 'loom_block'
        AND $aggregate_id = $payload.block_id AND $payload.type = 'knowledge_loom_block_mutated' AND $payload.operation = 'update'
        AND type::record('loom_blocks', $payload.block_id).workspace_id = type::record('workspaces', $wsids[0]) {
        RETURN ($write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)
                AND fn::mt120_loom_block_access($payload.block_id, $wsids[0], 'update', 'fs.write'))
            OR (!$write AND fn::mt120_loom_block_access($payload.block_id, $wsids[0], 'read', 'fs.read'));
    };
    IF (($event = 'KNOWLEDGE_LOOM_FOLDER_MUTATED' AND $source = 'loom_folder' AND $aggregate = 'loom_folder')
        OR ($event = 'KNOWLEDGE_LOOM_TAG_MUTATED' AND $source = 'loom_edge' AND $aggregate = 'loom_edge')
        OR ($event = 'KNOWLEDGE_LOOM_BLOCK_MUTATED' AND $source = 'loom_block' AND $aggregate = 'loom_block')
        OR ($event = 'KNOWLEDGE_LOOM_BLOCK_INDEXED' AND (($source = 'loom_block_knowledge_bridge' AND $aggregate = 'knowledge_loom_block')
            OR ($source = 'loom_search_v2' AND $aggregate = 'loom_block_search_index')))
        OR ($event = 'KNOWLEDGE_LOOM_WIKI_MUTATED' AND $source = 'loom_wiki' AND $aggregate = 'loom_wiki_overlay')
        OR ($event = 'KNOWLEDGE_PROJECTION_REBUILT' AND $source IN ['project_wiki_compiler', 'project_wiki_drift_checker']
            AND $aggregate = 'knowledge_wiki' AND $aggregate_id = $wsids[0])
        OR ($event = 'KNOWLEDGE_QUICK_SWITCHER_RECENT_RECORDED' AND $source = 'quick_switcher_recents' AND $aggregate = 'quick_switcher_recent')
        OR ($event IN ['AI_EDIT_PROPOSAL_RECORDED', 'AI_EDIT_PROPOSAL_DECIDED'] AND $source IN ['loom_ai_job', 'loom_ai_promotion'] AND $aggregate = 'loom_ai_suggestion')
        OR ($event IN ['PROMOTION_REQUESTED', 'PROMOTION_ACCEPTED', 'PROMOTION_REJECTED'] AND $source = 'loom_ai_promotion' AND $aggregate = 'loom_ai_promotion')
        OR ($event = 'KNOWLEDGE_LOOM_CANVAS_BOARD_RECORDED' AND $source = 'loom_canvas_board' AND $aggregate = 'loom_canvas_board'
            AND $payload.op = 'viewport' AND $resource.resource_kind = 'loom_block'))
        AND $capability = 'fs.write' AND $action IN ['create', 'update', 'delete'] {
        IF $resource.resource_kind = 'workspace' AND $resource.external_resource_id = $wsids[0] {
            RETURN ($write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)
                    AND fn::mt109_has_workspace_access($wsids[0], $action, 'fs.write'))
                OR (!$write AND fn::mt109_has_workspace_access($wsids[0], 'read', 'fs.read'));
        };
        IF $resource.resource_kind IN ['loom_block', 'rich_document'] AND $action = 'update'
            AND ($resource.external_resource_id = $payload.block_id OR $resource.external_resource_id = $payload.source_block_id) {
            LET $block = type::record('loom_blocks', $resource.external_resource_id);
            RETURN ($write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)
                    AND fn::mt120_loom_endpoint_access($block, $wsids[0], 'update', 'fs.write'))
                OR (!$write AND fn::mt120_loom_endpoint_access($block, $wsids[0], 'read', 'fs.read'));
        };
    };
    IF $resource.resource_kind != 'loom_block' OR $resource.external_resource_id != $payload.canvas_block_id
        OR $capability != 'fs.write' OR $action != 'update'
        OR $event != 'KNOWLEDGE_LOOM_CANVAS_BOARD_RECORDED' OR $source != 'loom_canvas_board'
        OR $aggregate != 'loom_canvas_placement' OR $aggregate_id != $payload.placement_id
        OR $payload.type NOT IN ['knowledge_loom_canvas_placement_recorded', 'knowledge_loom_canvas_placement_removed']
        OR (($payload.type = 'knowledge_loom_canvas_placement_recorded' AND $payload.op != 'create')
            OR ($payload.type = 'knowledge_loom_canvas_placement_removed' AND $payload.op != 'remove_placement'))
        OR $payload.canvas_block_id = NONE OR $payload.placed_block_id = NONE
        OR type::record('loom_blocks', $payload.canvas_block_id).workspace_id != type::record('workspaces', $wsids[0])
        OR type::record('loom_blocks', $payload.canvas_block_id).content_type != 'canvas'
        OR type::record('loom_blocks', $payload.placed_block_id).workspace_id != type::record('workspaces', $wsids[0]) { RETURN false; };
    IF $write AND array::len(SELECT id FROM loom_canvas_placements WHERE placement_id = $payload.placement_id
        AND workspace_id = type::record('workspaces', $wsids[0])
        AND canvas_block_id = type::record('loom_canvas_boards', $payload.canvas_block_id)
        AND placed_block_id = type::record('loom_blocks', $payload.placed_block_id)) != 1 { RETURN false; };
    RETURN ($write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)
            AND fn::mt120_loom_block_access($payload.canvas_block_id, $wsids[0], 'update', 'fs.write')
            AND (fn::mt120_loom_block_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read') OR fn::mt120_document_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read')))
        OR (!$write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)
            AND fn::mt120_loom_block_access($payload.canvas_block_id, $wsids[0], 'update', 'fs.write')
            AND (fn::mt120_loom_block_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read') OR fn::mt120_document_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read')))
        OR (!$write AND fn::mt120_loom_block_access($payload.canvas_block_id, $wsids[0], 'read', 'fs.read')
            AND (fn::mt120_loom_block_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read') OR fn::mt120_document_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read')));
};
DEFINE FUNCTION OVERWRITE fn::mt120_document_receipt($resource: option<record<protected_resources>>, $session: option<record<authenticated_sessions>>, $capability: option<string>, $action: option<string>, $wsids: array<string>, $event: string, $source: string, $aggregate: string, $document: string, $payload: object, $actor_kind: string, $actor_id: string, $write: bool) {
    RETURN fn::mt109_live_session() AND $resource != NONE AND $session != NONE
        AND $resource.resource_kind = 'rich_document' AND $resource.external_resource_id = $document
        AND $resource.owner_account_id = $auth.account_id AND $resource.access_space_id = $auth.access_space_id
        AND array::len($wsids) = 1 AND $resource.parent_resource_id.external_resource_id = $wsids[0]
        AND $capability = 'fs.write' AND $action IN ['create', 'update', 'delete']
        AND $aggregate = 'knowledge_rich_document' AND $source = 'knowledge_documents_api'
        AND $payload.workspace_id = $wsids[0]
        AND $payload.minted_by_principal = record::id($session.principal_id)
        AND $actor_kind = $session.principal_id.actor_kind AND $actor_id = $session.principal_id.actor_id
        AND (($action IN ['create', 'update'] AND $event = 'KNOWLEDGE_RICH_DOCUMENT_SAVED' AND $payload.event IN ['created', 'saved', 'imported', 'embed_repair', 'renamed', 'moved', 'batch'])
             OR ($action = 'update' AND $event = 'KNOWLEDGE_CRDT_RECOVERY_RECEIPT_RECORDED' AND $payload.event IN ['draft_saved', 'draft_cleared', 'draft_noop_cleared'])
             OR ($action = 'delete' AND $event = 'KNOWLEDGE_RICH_DOCUMENT_DELETED' AND $payload.event = 'deleted'))
        AND (($write AND $session = $auth.id
                  AND fn::mt109_ledger_access($resource, $session, $capability, $action)
                  AND fn::mt120_document_access($document, $wsids[0], $action, 'fs.write'))
             OR (!$write AND fn::mt120_document_access($document, $wsids[0], 'read', 'fs.read')));
};
DEFINE FUNCTION OVERWRITE fn::mt120_workspace_state_receipt($resource: option<record<protected_resources>>, $session: option<record<authenticated_sessions>>, $capability: option<string>, $action: option<string>, $wsids: array<string>, $event: string, $source: string, $aggregate: string, $workspace: string, $payload: object, $actor_kind: string, $actor_id: string, $write: bool) {
    RETURN fn::mt109_live_session() AND $resource != NONE AND $session != NONE
        AND $resource.resource_kind = 'workspace' AND $resource.external_resource_id = $workspace
        AND $resource.owner_account_id = $auth.account_id AND $resource.access_space_id = $auth.access_space_id
        AND array::len($wsids) = 1 AND $wsids[0] = $workspace AND $payload.workspace_id = $workspace
        AND $capability = 'fs.write' AND $action = 'update'
        AND $actor_kind = $session.principal_id.actor_kind AND $actor_id = $session.principal_id.actor_id
        AND (($event = 'KNOWLEDGE_WORKBENCH_LAYOUT_STATE_RECORDED' AND $source = 'workbench_layout_state' AND $aggregate = 'workbench_layout_state')
          OR ($event = 'KNOWLEDGE_WORKSPACE_SETTINGS_STATE_RECORDED' AND $source = 'workspace_settings_state' AND $aggregate = 'workspace_settings_state')
          OR ($event = 'KNOWLEDGE_WORKSPACE_SEARCH_BOOKMARK_STATE_RECORDED' AND $source = 'workspace_search_bookmark_state' AND $aggregate = 'workspace_search_bookmark_state'))
        AND (($write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)
              AND fn::mt109_has_workspace_access($workspace, 'update', 'fs.write'))
          OR (!$write AND fn::mt109_has_workspace_access($workspace, 'read', 'fs.read')));
};
-- MT120_DOCUMENT_ACCESS_END
"#;
const MT120_IDEMPOTENCY_BLOCK: &str = r#"-- MT120_IDEMPOTENCY_BEGIN
DEFINE FIELD OVERWRITE rich_document_id ON TABLE knowledge_idempotency_keys TYPE option<record<knowledge_rich_documents>>;
-- MT120_IDEMPOTENCY_END
"#;
const MT120_DOCUMENT_TABLE_UPGRADES: &[(&str, &str)] = &[
    (
        r#"DEFINE TABLE OVERWRITE knowledge_workspace_search_bookmark_states SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_workspace_search_bookmark_states SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')
                FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') AND $before.workspace_id = $after.workspace_id
                FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_workspace_settings_states SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_workspace_settings_states SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')
                FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') AND $before.workspace_id = $after.workspace_id
                FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_workbench_layout_states SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_workbench_layout_states SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')
                FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') AND $before.workspace_id = $after.workspace_id
                FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_rich_documents SCHEMAFULL
    PERMISSIONS FOR select WHERE deleted_at = NONE AND fn::mt109_source_read('rich_document', rich_document_id, record::id(workspace_id), 'workspace', record::id(workspace_id))
                FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_rich_documents SCHEMAFULL
    PERMISSIONS FOR select WHERE (deleted_at = NONE AND (fn::mt109_source_read('rich_document', rich_document_id, record::id(workspace_id), 'workspace', record::id(workspace_id)) OR fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'read', 'fs.read'))) OR (deleted_at != NONE AND fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write'))
                FOR create WHERE fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'create', 'fs.write')
                FOR update WHERE fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write')
                FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_rich_document_versions SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_rich_document_versions SCHEMAFULL
    PERMISSIONS FOR select WHERE rich_document_id != NONE AND rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'read', 'fs.read')
                FOR create WHERE rich_document_id != NONE AND rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'update', 'fs.write')
                FOR update NONE
                FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_rich_document_drafts SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_rich_document_drafts SCHEMAFULL
    PERMISSIONS FOR select WHERE rich_document_id != NONE AND rich_document_id.deleted_at = NONE AND workspace_id = rich_document_id.workspace_id AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'read', 'fs.read')
                FOR create WHERE rich_document_id != NONE AND rich_document_id.deleted_at = NONE AND workspace_id = rich_document_id.workspace_id AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'update', 'fs.write')
                FOR update WHERE rich_document_id != NONE AND rich_document_id.deleted_at = NONE AND workspace_id = rich_document_id.workspace_id AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'update', 'fs.write')
                FOR delete WHERE rich_document_id != NONE AND rich_document_id.deleted_at = NONE AND workspace_id = rich_document_id.workspace_id AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'update', 'fs.write');"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_idempotency_keys SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_idempotency_keys SCHEMAFULL
    PERMISSIONS FOR select WHERE operation_kind = 'rich_document_save' AND rich_document_id != NONE AND rich_document_id.workspace_id = workspace_id AND fn::mt120_document_access(record::id(rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE operation_kind = 'rich_document_save' AND rich_document_id != NONE AND rich_document_id.workspace_id = workspace_id AND fn::mt120_document_access(record::id(rich_document_id), record::id(workspace_id), 'update', 'fs.write')
                FOR update NONE
                FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE loom_blocks SCHEMAFULL
    PERMISSIONS FOR select WHERE (source_rich_document_id = NONE AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'workspace', record::id(workspace_id))) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'rich_document', record::id(source_rich_document_id)) AND fn::mt109_source_read('rich_document', record::id(source_rich_document_id), record::id(workspace_id), 'workspace', record::id(workspace_id)) AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256)
                FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE loom_blocks SCHEMAFULL
    PERMISSIONS FOR select WHERE ((source_rich_document_id = NONE AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'workspace', record::id(workspace_id))) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'rich_document', record::id(source_rich_document_id)) AND fn::mt109_source_read('rich_document', record::id(source_rich_document_id), record::id(workspace_id), 'workspace', record::id(workspace_id)) AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256)) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'read', 'fs.read'))
                FOR create WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND (fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))
                FOR update WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')
                FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE loom_block_search_index SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE loom_block_search_index SCHEMAFULL
    PERMISSIONS FOR select WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND (fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))
                FOR update WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')
                FOR delete WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write');"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_document_backlinks SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_document_backlinks SCHEMAFULL
    PERMISSIONS FOR select WHERE source_document_id.workspace_id = workspace_id AND link_kind = 'wikilink' AND fn::mt120_document_access(record::id(source_document_id), record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_document_access(target, record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE source_document_id.workspace_id = workspace_id AND link_kind = 'wikilink' AND fn::mt120_document_access(record::id(source_document_id), record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(target, record::id(workspace_id), 'read', 'fs.read')
                FOR update WHERE source_document_id.workspace_id = workspace_id AND link_kind = 'wikilink' AND fn::mt120_document_access(record::id(source_document_id), record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(target, record::id(workspace_id), 'read', 'fs.read')
                FOR delete WHERE source_document_id.workspace_id = workspace_id AND link_kind = 'wikilink' AND fn::mt120_document_access(record::id(source_document_id), record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(target, record::id(workspace_id), 'read', 'fs.read');"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE loom_edges SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE loom_edges SCHEMAFULL
    PERMISSIONS FOR select WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR update WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR delete WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read');"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)
                FOR create WHERE fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)
                FOR update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL
    PERMISSIONS FOR select WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false)
                FOR create WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true)
                FOR update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE workspaces SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(id), 'read', 'fr.read') OR fn::mt109_has_workspace_access(record::id(id), 'read', 'memory.read') OR fn::mt109_has_grant('reconciliation_queue', 'mt109-protected-reconciliation:' + record::id(id), 'reconcile', 'memory.commit') FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE workspaces SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(id), 'read', 'fs.read') OR fn::mt109_has_workspace_access(record::id(id), 'read', 'fr.read') OR fn::mt109_has_workspace_access(record::id(id), 'read', 'memory.read') OR fn::mt109_has_grant('reconciliation_queue', 'mt109-protected-reconciliation:' + record::id(id), 'reconcile', 'memory.commit') FOR create, update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_rich_document_title_anchors SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_rich_document_title_anchors SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'read', 'fs.read')
                FOR create, update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_document_embeds SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_document_embeds SCHEMAFULL
    PERMISSIONS FOR select WHERE rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'read', 'fs.read')
                FOR create WHERE rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'update', 'fs.write')
                FOR update WHERE rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'update', 'fs.write') AND $before.rich_document_id = $after.rich_document_id
                FOR delete WHERE rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'update', 'fs.write');"#,
    ),
    (
        r#"DEFINE FUNCTION OVERWRITE fn::mt109_live_session() {
    RETURN $auth != NONE
        AND $auth.revoked_at = NONE
        AND $auth.expires_at > time::now()
        AND $auth.account_id.status = 'enabled'
        AND $auth.principal_id.status = 'enabled'
        AND $auth.access_space_id.status = 'active'
        AND $auth.account_id.revocation_epoch = $auth.account_revocation_epoch
        AND $auth.principal_id.revocation_epoch = $auth.principal_revocation_epoch
        AND $auth.access_space_id.revocation_epoch = $auth.space_revocation_epoch
        AND $auth.account_id.policy_version <= $auth.policy_version
        AND $auth.principal_id.policy_version <= $auth.policy_version
        AND $auth.access_space_id.policy_version <= $auth.policy_version;
};"#,
        r#"DEFINE FUNCTION OVERWRITE fn::mt109_live_session() {
    RETURN $auth != NONE
        AND $auth.revoked_at = NONE
        AND $auth.expires_at > time::now()
        AND $auth.account_id.status = 'enabled'
        AND $auth.principal_id.status = 'enabled'
        AND $auth.access_space_id.status = 'active'
        AND $auth.principal_id.account_id = $auth.account_id
        AND $auth.access_space_id.account_id = $auth.account_id
        AND $auth.account_id.revocation_epoch = $auth.account_revocation_epoch
        AND $auth.principal_id.revocation_epoch = $auth.principal_revocation_epoch
        AND $auth.access_space_id.revocation_epoch = $auth.space_revocation_epoch
        AND $auth.account_id.policy_version <= $auth.policy_version
        AND $auth.principal_id.policy_version <= $auth.policy_version
        AND $auth.access_space_id.policy_version <= $auth.policy_version;
};"#,
    ),
    (
        r#"DEFINE FUNCTION OVERWRITE fn::mt109_has_grant($kind: string, $external: string, $action: string, $capability: string) {
    RETURN fn::mt109_live_session()
        AND (($auth.delegated_capabilities CONTAINS '*') OR ($auth.delegated_capabilities CONTAINS $capability))
        AND array::len((SELECT id FROM resource_grants
            WHERE status = 'active'
              AND revoked_at = NONE
              AND (expires_at = NONE OR expires_at > time::now())
              AND account_id = $auth.account_id
              AND principal_id = $auth.principal_id
              AND access_space_id = $auth.access_space_id
              AND resource_id.lifecycle_state = 'active'
              AND resource_id.owner_account_id = $auth.account_id
              AND resource_id.access_space_id = $auth.access_space_id
              AND resource_id.resource_kind = $kind
              AND resource_id.external_resource_id = $external
              AND ($kind != 'reconciliation_queue' OR (principal_id.principal_kind = 'service_identity' AND principal_id.capability_profile_id = 'MT109Reconciler'))
              AND (actions CONTAINS $action)
              AND (capability_ids CONTAINS $capability)
              AND delegation_chain = $auth.delegation_chain)) > 0;
};"#,
        r#"DEFINE FUNCTION OVERWRITE fn::mt109_has_grant($kind: string, $external: string, $action: string, $capability: string) {
    RETURN fn::mt109_live_session()
        AND (($auth.delegated_capabilities CONTAINS '*') OR ($auth.delegated_capabilities CONTAINS $capability))
        AND (($auth.principal_id.delegated_capabilities CONTAINS '*') OR ($auth.principal_id.delegated_capabilities CONTAINS $capability))
        AND array::len((SELECT id FROM resource_grants
            WHERE status = 'active'
              AND revoked_at = NONE
              AND (expires_at = NONE OR expires_at > time::now())
              AND account_id = $auth.account_id
              AND principal_id = $auth.principal_id
              AND access_space_id = $auth.access_space_id
              AND resource_id.lifecycle_state = 'active'
              AND resource_id.created_by_principal_id.status = 'enabled'
              AND resource_id.policy_version <= policy_version
              AND policy_version <= $auth.policy_version
              AND resource_id.owner_account_id = $auth.account_id
              AND resource_id.access_space_id = $auth.access_space_id
              AND resource_id.resource_kind = $kind
              AND resource_id.external_resource_id = $external
              AND ($kind != 'reconciliation_queue' OR (principal_id.principal_kind = 'service_identity' AND principal_id.capability_profile_id = 'MT109Reconciler'))
              AND (actions CONTAINS $action)
              AND (capability_ids CONTAINS $capability)
              AND delegation_chain = $auth.delegation_chain)) > 0;
};"#,
    ),
    (
        r#"DEFINE FUNCTION OVERWRITE fn::mt109_has_workspace_access($external: string, $action: string, $capability: string) {
    RETURN fn::mt109_live_session()
        AND (($auth.delegated_capabilities CONTAINS '*') OR ($auth.delegated_capabilities CONTAINS $capability))
        AND array::len((SELECT id FROM resource_grants
            WHERE status = 'active'
              AND revoked_at = NONE
              AND (expires_at = NONE OR expires_at > time::now())
              AND account_id = $auth.account_id
              AND principal_id = $auth.principal_id
              AND access_space_id = $auth.access_space_id
              AND resource_id.lifecycle_state = 'active'
              AND resource_id.owner_account_id = $auth.account_id
              AND resource_id.access_space_id = $auth.access_space_id
              AND resource_id.resource_kind = 'workspace'
              AND resource_id.external_resource_id = $external
              AND (actions CONTAINS $action)
              AND (capability_ids CONTAINS $capability)
              AND delegation_chain = $auth.delegation_chain)) > 0;
};"#,
        r#"DEFINE FUNCTION OVERWRITE fn::mt109_has_workspace_access($external: string, $action: string, $capability: string) {
    RETURN fn::mt109_live_session()
        AND (($auth.delegated_capabilities CONTAINS '*') OR ($auth.delegated_capabilities CONTAINS $capability))
        AND (($auth.principal_id.delegated_capabilities CONTAINS '*') OR ($auth.principal_id.delegated_capabilities CONTAINS $capability))
        AND array::len((SELECT id FROM resource_grants
            WHERE status = 'active'
              AND revoked_at = NONE
              AND (expires_at = NONE OR expires_at > time::now())
              AND account_id = $auth.account_id
              AND principal_id = $auth.principal_id
              AND access_space_id = $auth.access_space_id
              AND resource_id.lifecycle_state = 'active'
              AND resource_id.created_by_principal_id.status = 'enabled'
              AND resource_id.policy_version <= policy_version
              AND policy_version <= $auth.policy_version
              AND resource_id.owner_account_id = $auth.account_id
              AND resource_id.access_space_id = $auth.access_space_id
              AND resource_id.resource_kind = 'workspace'
              AND resource_id.external_resource_id = $external
              AND (actions CONTAINS $action)
              AND (capability_ids CONTAINS $capability)
              AND delegation_chain = $auth.delegation_chain)) > 0;
};"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE local_accounts TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE id = $auth.account_id FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE local_accounts TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE id = $auth.account_id FOR create NONE FOR update WHERE fn::mt109_live_session() AND id = $auth.account_id AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.account_key = $after.account_key AND $before.account_role = $after.account_role AND $before.status = $after.status AND $before.revocation_epoch = $after.revocation_epoch AND $before.policy_version = $after.policy_version AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at AND $before.password_verifier = $after.password_verifier FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE principals TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE id = $auth.principal_id FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE principals TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE id = $auth.principal_id FOR create NONE FOR update WHERE fn::mt109_live_session() AND id = $auth.principal_id AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.principal_key = $after.principal_key AND $before.account_id = $after.account_id AND $before.principal_kind = $after.principal_kind AND $before.actor_kind = $after.actor_kind AND $before.actor_id = $after.actor_id AND $before.capability_profile_id = $after.capability_profile_id AND $before.delegated_capabilities = $after.delegated_capabilities AND $before.status = $after.status AND $before.revocation_epoch = $after.revocation_epoch AND $before.policy_version = $after.policy_version AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE access_spaces TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE account_id = $auth.account_id AND id = $auth.access_space_id FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE access_spaces TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE account_id = $auth.account_id AND id = $auth.access_space_id FOR create NONE FOR update WHERE fn::mt109_live_session() AND id = $auth.access_space_id AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.space_key = $after.space_key AND $before.account_id = $after.account_id AND $before.name = $after.name AND $before.status = $after.status AND $before.revocation_epoch = $after.revocation_epoch AND $before.policy_version = $after.policy_version AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE authenticated_sessions TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE id = $auth.id FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE authenticated_sessions TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE id = $auth.id FOR create NONE FOR update WHERE fn::mt109_live_session() AND id = $auth.id AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.account_id = $after.account_id AND $before.principal_id = $after.principal_id AND $before.access_space_id = $after.access_space_id AND $before.token_hash = $after.token_hash AND $before.channel_binding_hash = $after.channel_binding_hash AND $before.authentication_strength = $after.authentication_strength AND $before.delegated_capabilities = $after.delegated_capabilities AND $before.delegation_chain = $after.delegation_chain AND $before.account_revocation_epoch = $after.account_revocation_epoch AND $before.principal_revocation_epoch = $after.principal_revocation_epoch AND $before.space_revocation_epoch = $after.space_revocation_epoch AND $before.policy_version = $after.policy_version AND $before.issued_at = $after.issued_at AND $before.expires_at = $after.expires_at AND $before.revoked_at = $after.revoked_at FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE protected_resources TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE
    lifecycle_state = 'active'
    AND owner_account_id = $auth.account_id
    AND access_space_id = $auth.access_space_id
    AND owner_account_id.status = 'enabled'
    AND created_by_principal_id.status = 'enabled'
    AND access_space_id.status = 'active'
    AND array::len((SELECT id FROM resource_grants WHERE resource_id = $parent.id AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id)) > 0,
  FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE protected_resources TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE
    lifecycle_state = 'active'
    AND owner_account_id = $auth.account_id
    AND access_space_id = $auth.access_space_id
    AND owner_account_id.status = 'enabled'
    AND created_by_principal_id.status = 'enabled'
    AND access_space_id.status = 'active'
    AND array::len((SELECT id FROM resource_grants WHERE resource_id = $parent.id AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id)) > 0,
  FOR create WHERE fn::mt120_resource_create($this) FOR update WHERE fn::mt109_live_session() AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id AND fn::mt109_has_grant(resource_kind, external_resource_id, 'read', 'fs.read') AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.resource_kind = $after.resource_kind AND $before.external_resource_id = $after.external_resource_id AND $before.owner_account_id = $after.owner_account_id AND $before.created_by_principal_id = $after.created_by_principal_id AND $before.created_in_session_id = $after.created_in_session_id AND $before.access_space_id = $after.access_space_id AND $before.parent_resource_id = $after.parent_resource_id AND $before.schema_version = $after.schema_version AND $before.lifecycle_state = $after.lifecycle_state AND $before.policy_version = $after.policy_version AND $before.classification = $after.classification AND $before.storage_locator_hash = $after.storage_locator_hash AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at AND $before.creator_grant_id = $after.creator_grant_id FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE resource_grants TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE
    status = 'active'
    AND account_id = $auth.account_id
    AND principal_id = $auth.principal_id
    AND access_space_id = $auth.access_space_id,
  FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE resource_grants TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE
    status = 'active'
    AND account_id = $auth.account_id
    AND principal_id = $auth.principal_id
    AND access_space_id = $auth.access_space_id,
  FOR create WHERE fn::mt120_creator_grant($this) FOR update WHERE fn::mt109_live_session() AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND policy_version <= $auth.policy_version AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.account_id = $after.account_id AND $before.principal_id = $after.principal_id AND $before.access_space_id = $after.access_space_id AND $before.resource_id = $after.resource_id AND $before.actions = $after.actions AND $before.capability_ids = $after.capability_ids AND $before.delegation_chain = $after.delegation_chain AND $before.status = $after.status AND $before.grant_version = $after.grant_version AND $before.policy_version = $after.policy_version AND $before.expires_at = $after.expires_at AND $before.revoked_at = $after.revoked_at AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at FOR delete NONE;"#,
    ),
    (
        r#"DEFINE FIELD OVERWRITE external_resource_id ON TABLE protected_resources TYPE string ASSERT string::len($value) > 0 PERMISSIONS NONE;"#,
        r#"DEFINE FIELD OVERWRITE external_resource_id ON TABLE protected_resources TYPE string ASSERT string::len($value) > 0 PERMISSIONS FOR select NONE FOR create WHERE fn::mt120_resource_create($this) FOR update NONE;"#,
    ),
    (
        r#"DEFINE FIELD OVERWRITE storage_locator_hash ON TABLE protected_resources TYPE string ASSERT string::len($value) = 64 PERMISSIONS NONE;"#,
        r#"DEFINE FIELD OVERWRITE storage_locator_hash ON TABLE protected_resources TYPE string ASSERT string::len($value) = 64 PERMISSIONS FOR select NONE FOR create WHERE fn::mt120_resource_create($this) FOR update NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE workspaces SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(id), 'read', 'fs.read') OR fn::mt109_has_workspace_access(record::id(id), 'read', 'fr.read') OR fn::mt109_has_workspace_access(record::id(id), 'read', 'memory.read') OR fn::mt109_has_grant('reconciliation_queue', 'mt109-protected-reconciliation:' + record::id(id), 'reconcile', 'memory.commit') FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE workspaces SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(id), 'read', 'fs.read') OR fn::mt109_has_workspace_access(record::id(id), 'read', 'fr.read') OR fn::mt109_has_workspace_access(record::id(id), 'read', 'memory.read') OR fn::mt109_has_grant('reconciliation_queue', 'mt109-protected-reconciliation:' + record::id(id), 'reconcile', 'memory.commit') FOR create WHERE fn::mt120_workspace_create(created_in_session_id) FOR update NONE FOR delete WHERE fn::mt120_workspace_delete(record::id(id));"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_rich_documents SCHEMAFULL
    PERMISSIONS FOR select WHERE (deleted_at = NONE AND (fn::mt109_source_read('rich_document', rich_document_id, record::id(workspace_id), 'workspace', record::id(workspace_id)) OR fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'read', 'fs.read'))) OR (deleted_at != NONE AND fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write'))
                FOR create WHERE fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'create', 'fs.write')
                FOR update WHERE fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write')
                FOR delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_rich_documents SCHEMAFULL
    PERMISSIONS FOR select WHERE (deleted_at = NONE AND (fn::mt109_source_read('rich_document', rich_document_id, record::id(workspace_id), 'workspace', record::id(workspace_id)) OR fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'read', 'fs.read'))) OR (deleted_at != NONE AND fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write'))
                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND deleted_at = NONE AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')
                FOR update WHERE fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write')
                FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE protected_resources TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE
    lifecycle_state = 'active'
    AND owner_account_id = $auth.account_id
    AND access_space_id = $auth.access_space_id
    AND owner_account_id.status = 'enabled'
    AND created_by_principal_id.status = 'enabled'
    AND access_space_id.status = 'active'
    AND array::len((SELECT id FROM resource_grants WHERE resource_id = $parent.id AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id)) > 0,
  FOR create WHERE fn::mt120_resource_create($this) FOR update WHERE fn::mt109_live_session() AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id AND fn::mt109_has_grant(resource_kind, external_resource_id, 'read', 'fs.read') AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.resource_kind = $after.resource_kind AND $before.external_resource_id = $after.external_resource_id AND $before.owner_account_id = $after.owner_account_id AND $before.created_by_principal_id = $after.created_by_principal_id AND $before.created_in_session_id = $after.created_in_session_id AND $before.access_space_id = $after.access_space_id AND $before.parent_resource_id = $after.parent_resource_id AND $before.schema_version = $after.schema_version AND $before.lifecycle_state = $after.lifecycle_state AND $before.policy_version = $after.policy_version AND $before.classification = $after.classification AND $before.storage_locator_hash = $after.storage_locator_hash AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at AND $before.creator_grant_id = $after.creator_grant_id FOR delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE protected_resources TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE
    lifecycle_state = 'active'
    AND owner_account_id = $auth.account_id
    AND access_space_id = $auth.access_space_id
    AND owner_account_id.status = 'enabled'
    AND created_by_principal_id.status = 'enabled'
    AND access_space_id.status = 'active'
    AND array::len((SELECT id FROM resource_grants WHERE resource_id = $parent.id AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id)) > 0,
  FOR create WHERE fn::mt120_resource_create($this) FOR update WHERE fn::mt109_live_session() AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id AND (fn::mt109_has_grant(resource_kind, external_resource_id, 'create', 'fs.write') OR fn::mt109_has_grant(resource_kind, external_resource_id, 'update', 'fs.write') OR fn::mt109_has_grant(resource_kind, external_resource_id, 'delete', 'fs.write') OR fn::mt109_has_grant(resource_kind, external_resource_id, 'read', 'fr.read')) AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.resource_kind = $after.resource_kind AND $before.external_resource_id = $after.external_resource_id AND $before.owner_account_id = $after.owner_account_id AND $before.created_by_principal_id = $after.created_by_principal_id AND $before.created_in_session_id = $after.created_in_session_id AND $before.access_space_id = $after.access_space_id AND $before.parent_resource_id = $after.parent_resource_id AND $before.schema_version = $after.schema_version AND $before.lifecycle_state = $after.lifecycle_state AND $before.policy_version = $after.policy_version AND $before.classification = $after.classification AND $before.storage_locator_hash = $after.storage_locator_hash AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at AND $before.creator_grant_id = $after.creator_grant_id FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE loom_blocks SCHEMAFULL
    PERMISSIONS FOR select WHERE ((source_rich_document_id = NONE AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'workspace', record::id(workspace_id))) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'rich_document', record::id(source_rich_document_id)) AND fn::mt109_source_read('rich_document', record::id(source_rich_document_id), record::id(workspace_id), 'workspace', record::id(workspace_id)) AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256)) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'read', 'fs.read'))
                FOR create WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND (fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))
                FOR update WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')
                FOR delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE loom_blocks SCHEMAFULL
    PERMISSIONS FOR select WHERE ((source_rich_document_id = NONE AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'workspace', record::id(workspace_id))) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'rich_document', record::id(source_rich_document_id)) AND fn::mt109_source_read('rich_document', record::id(source_rich_document_id), record::id(workspace_id), 'workspace', record::id(workspace_id)) AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256)) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'read', 'fs.read'))
                FOR create WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND (fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))
                FOR update WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')
                FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id));"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE loom_edges SCHEMAFULL
    PERMISSIONS FOR select WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR update WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR delete WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read');"#,
        r#"DEFINE TABLE OVERWRITE loom_edges SCHEMAFULL
    PERMISSIONS FOR select WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR update WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR delete WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read') OR fn::mt120_workspace_delete(record::id(workspace_id));"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE loom_block_search_index SCHEMAFULL
    PERMISSIONS FOR select WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND (fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))
                FOR update WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')
                FOR delete WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write');"#,
        r#"DEFINE TABLE OVERWRITE loom_block_search_index SCHEMAFULL
    PERMISSIONS FOR select WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND (fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))
                FOR update WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')
                FOR delete WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE loom_block_view_fr_outbox SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE loom_block_view_fr_outbox SCHEMAFULL PERMISSIONS FOR select, create, update NONE FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id));"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE loom_canvas_visual_edges SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE loom_canvas_visual_edges SCHEMAFULL PERMISSIONS FOR select, create, update NONE FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id));"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE loom_canvas_placements SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE loom_canvas_placements SCHEMAFULL PERMISSIONS FOR select, create, update NONE FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id));"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE atelier_intake_item_loom_projection SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE atelier_intake_item_loom_projection SCHEMAFULL PERMISSIONS FOR select, create, update NONE FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id));"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_rich_documents SCHEMAFULL
    PERMISSIONS FOR select WHERE (deleted_at = NONE AND (fn::mt109_source_read('rich_document', rich_document_id, record::id(workspace_id), 'workspace', record::id(workspace_id)) OR fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'read', 'fs.read'))) OR (deleted_at != NONE AND fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write'))
                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND deleted_at = NONE AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')
                FOR update WHERE fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write')
                FOR delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_rich_documents SCHEMAFULL
    PERMISSIONS FOR select WHERE (deleted_at = NONE AND (fn::mt109_source_read('rich_document', rich_document_id, record::id(workspace_id), 'workspace', record::id(workspace_id)) OR fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'read', 'fs.read'))) OR (deleted_at != NONE AND fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write'))
                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND deleted_at = NONE AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')
                FOR update WHERE (fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write') AND $before.deleted_at = $after.deleted_at AND $before.deleted_receipt_event_id = $after.deleted_receipt_event_id) OR (fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write') AND $before.deleted_at = NONE AND $after.deleted_at != NONE AND $after.deleted_receipt_event_id != NONE AND $before.rich_document_id = $after.rich_document_id AND $before.workspace_id = $after.workspace_id AND $before.document_id = $after.document_id AND $before.title = $after.title AND $before.schema_version = $after.schema_version AND $before.doc_version = $after.doc_version AND $before.content_json = $after.content_json AND $before.content_sha256 = $after.content_sha256 AND $before.crdt_document_id = $after.crdt_document_id AND $before.crdt_snapshot_id = $after.crdt_snapshot_id AND $before.promotion_receipt_event_id = $after.promotion_receipt_event_id AND $before.project_ref = $after.project_ref AND $before.folder_ref = $after.folder_ref AND $before.authority_label = $after.authority_label AND $before.owner_actor_kind = $after.owner_actor_kind AND $before.owner_actor_id = $after.owner_actor_id AND $before.created_at = $after.created_at AND $before.created_in_session_id = $after.created_in_session_id)
                FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_rich_documents SCHEMAFULL
    PERMISSIONS FOR select WHERE (deleted_at = NONE AND (fn::mt109_source_read('rich_document', rich_document_id, record::id(workspace_id), 'workspace', record::id(workspace_id)) OR fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'read', 'fs.read'))) OR (deleted_at != NONE AND fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write'))
                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND deleted_at = NONE AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')
                FOR update WHERE (fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write') AND $before.deleted_at = $after.deleted_at AND $before.deleted_receipt_event_id = $after.deleted_receipt_event_id) OR (fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write') AND $before.deleted_at = NONE AND $after.deleted_at != NONE AND $after.deleted_receipt_event_id != NONE AND $before.rich_document_id = $after.rich_document_id AND $before.workspace_id = $after.workspace_id AND $before.document_id = $after.document_id AND $before.title = $after.title AND $before.schema_version = $after.schema_version AND $before.doc_version = $after.doc_version AND $before.content_json = $after.content_json AND $before.content_sha256 = $after.content_sha256 AND $before.crdt_document_id = $after.crdt_document_id AND $before.crdt_snapshot_id = $after.crdt_snapshot_id AND $before.promotion_receipt_event_id = $after.promotion_receipt_event_id AND $before.project_ref = $after.project_ref AND $before.folder_ref = $after.folder_ref AND $before.authority_label = $after.authority_label AND $before.owner_actor_kind = $after.owner_actor_kind AND $before.owner_actor_id = $after.owner_actor_id AND $before.created_at = $after.created_at AND $before.created_in_session_id = $after.created_in_session_id)
                FOR delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_rich_documents SCHEMAFULL
    PERMISSIONS FOR select WHERE (deleted_at = NONE AND (fn::mt109_source_read('rich_document', rich_document_id, record::id(workspace_id), 'workspace', record::id(workspace_id)) OR fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'read', 'fs.read'))) OR (deleted_at != NONE AND fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write'))
                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND deleted_at = NONE AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')
                FOR update WHERE (fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write') AND $before.deleted_at = $after.deleted_at AND $before.deleted_receipt_event_id = $after.deleted_receipt_event_id) OR (fn::mt120_document_delete(rich_document_id, record::id(workspace_id)) AND $before.deleted_at = NONE AND $after.deleted_at != NONE AND $after.deleted_receipt_event_id != NONE AND $before.rich_document_id = $after.rich_document_id AND $before.workspace_id = $after.workspace_id AND $before.document_id = $after.document_id AND $before.title = $after.title AND $before.schema_version = $after.schema_version AND $before.doc_version = $after.doc_version AND $before.content_json = $after.content_json AND $before.content_sha256 = $after.content_sha256 AND $before.crdt_document_id = $after.crdt_document_id AND $before.crdt_snapshot_id = $after.crdt_snapshot_id AND $before.promotion_receipt_event_id = $after.promotion_receipt_event_id AND $before.project_ref = $after.project_ref AND $before.folder_ref = $after.folder_ref AND $before.authority_label = $after.authority_label AND $before.owner_actor_kind = $after.owner_actor_kind AND $before.owner_actor_id = $after.owner_actor_id AND $before.created_at = $after.created_at AND $before.created_in_session_id = $after.created_in_session_id)
                FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE loom_blocks SCHEMAFULL
    PERMISSIONS FOR select WHERE ((source_rich_document_id = NONE AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'workspace', record::id(workspace_id))) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'rich_document', record::id(source_rich_document_id)) AND fn::mt109_source_read('rich_document', record::id(source_rich_document_id), record::id(workspace_id), 'workspace', record::id(workspace_id)) AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256)) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'read', 'fs.read'))
                FOR create WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND (fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))
                FOR update WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')
                FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id));"#,
        r#"DEFINE TABLE OVERWRITE loom_blocks SCHEMAFULL
    PERMISSIONS FOR select WHERE ((source_rich_document_id = NONE AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'workspace', record::id(workspace_id))) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'rich_document', record::id(source_rich_document_id)) AND fn::mt109_source_read('rich_document', record::id(source_rich_document_id), record::id(workspace_id), 'workspace', record::id(workspace_id)) AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256)) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'read', 'fs.read'))
                FOR create WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND (fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))
                FOR update WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')
                FOR delete WHERE (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND source_rich_document_id.workspace_id = workspace_id AND content_type = 'note' AND fn::mt120_document_delete(block_id, record::id(workspace_id))) OR fn::mt120_workspace_delete(record::id(workspace_id));"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE loom_block_search_index SCHEMAFULL
    PERMISSIONS FOR select WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND (fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))
                FOR update WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')
                FOR delete WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));"#,
        r#"DEFINE TABLE OVERWRITE loom_block_search_index SCHEMAFULL
    PERMISSIONS FOR select WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND (fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))
                FOR update WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')
                FOR delete WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id)) OR (block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND fn::mt120_document_delete(record::id(block_id.source_rich_document_id), record::id(workspace_id)));"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_rich_document_title_anchors SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'read', 'fs.read')
                FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_rich_document_title_anchors SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'read', 'fs.read')
                FOR create WHERE (fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'delete', 'fs.write')) FOR update WHERE (fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'delete', 'fs.write')) AND $before.workspace_id = $after.workspace_id AND $before.title_key = $after.title_key AND $before.anchor_key = $after.anchor_key FOR delete WHERE (fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_document_access(last_rich_document_id, record::id(workspace_id), 'delete', 'fs.write'));"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_spans SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_spans SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_index_source_read(source_id, source_id.workspace_id) FOR create, update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_entities SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_entities SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_entity_read(id) FOR create, update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_entity_spans SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_entity_spans SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_entity_read(entity_id) AND fn::mt120_index_source_read(span_id.source_id, entity_id.workspace_id) FOR create, update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_edges SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_edges SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_edge_read(id) FOR create, update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_edge_spans SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_edge_spans SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_edge_read(edge_id) AND fn::mt120_index_source_read(span_id.source_id, edge_id.workspace_id) FOR create, update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL
    PERMISSIONS FOR select WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false)
                FOR create WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true)
                FOR update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL
    PERMISSIONS FOR select WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false)
                FOR create WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true)
                FOR update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL
    PERMISSIONS FOR select WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false)
                FOR create WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true)
                FOR update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL
    PERMISSIONS FOR select WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false)
                FOR create WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true)
                FOR update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_agent_quiet_background_work SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_agent_quiet_background_work SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_nav_quiet_row($this, false) FOR create WHERE fn::mt120_nav_quiet_row($this, true) FOR update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE resource_grants TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE
    status = 'active'
    AND account_id = $auth.account_id
    AND principal_id = $auth.principal_id
    AND access_space_id = $auth.access_space_id,
  FOR create WHERE fn::mt120_creator_grant($this) FOR update WHERE fn::mt109_live_session() AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND policy_version <= $auth.policy_version AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.account_id = $after.account_id AND $before.principal_id = $after.principal_id AND $before.access_space_id = $after.access_space_id AND $before.resource_id = $after.resource_id AND $before.actions = $after.actions AND $before.capability_ids = $after.capability_ids AND $before.delegation_chain = $after.delegation_chain AND $before.status = $after.status AND $before.grant_version = $after.grant_version AND $before.policy_version = $after.policy_version AND $before.expires_at = $after.expires_at AND $before.revoked_at = $after.revoked_at AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at FOR delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE resource_grants TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE
    status = 'active'
    AND account_id = $auth.account_id
    AND principal_id = $auth.principal_id
    AND access_space_id = $auth.access_space_id,
  FOR create WHERE fn::mt120_creator_grant($this) FOR update WHERE fn::mt109_live_session() AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND policy_version <= $auth.policy_version  AND delegation_chain = $auth.delegation_chain AND resource_id.lifecycle_state = 'active' AND resource_id.owner_account_id = $auth.account_id AND resource_id.access_space_id = $auth.access_space_id AND resource_id.created_by_principal_id.status = 'enabled' AND resource_id.policy_version <= policy_version AND ((capability_ids CONTAINS 'fs.write' AND (actions CONTAINS 'create' OR actions CONTAINS 'update' OR actions CONTAINS 'delete') AND ($auth.delegated_capabilities CONTAINS '*' OR $auth.delegated_capabilities CONTAINS 'fs.write') AND ($auth.principal_id.delegated_capabilities CONTAINS '*' OR $auth.principal_id.delegated_capabilities CONTAINS 'fs.write')) OR (capability_ids CONTAINS 'fr.read' AND actions CONTAINS 'read' AND ($auth.delegated_capabilities CONTAINS '*' OR $auth.delegated_capabilities CONTAINS 'fr.read') AND ($auth.principal_id.delegated_capabilities CONTAINS '*' OR $auth.principal_id.delegated_capabilities CONTAINS 'fr.read'))) AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.account_id = $after.account_id AND $before.principal_id = $after.principal_id AND $before.access_space_id = $after.access_space_id AND $before.resource_id = $after.resource_id AND $before.actions = $after.actions AND $before.capability_ids = $after.capability_ids AND $before.delegation_chain = $after.delegation_chain AND $before.status = $after.status AND $before.grant_version = $after.grant_version AND $before.policy_version = $after.policy_version AND $before.expires_at = $after.expires_at AND $before.revoked_at = $after.revoked_at AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_rich_documents SCHEMAFULL
    PERMISSIONS FOR select WHERE (deleted_at = NONE AND (fn::mt109_source_read('rich_document', rich_document_id, record::id(workspace_id), 'workspace', record::id(workspace_id)) OR fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'read', 'fs.read'))) OR (deleted_at != NONE AND fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write'))
                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND deleted_at = NONE AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')
                FOR update WHERE (fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write') AND $before.deleted_at = $after.deleted_at AND $before.deleted_receipt_event_id = $after.deleted_receipt_event_id) OR (fn::mt120_document_delete(rich_document_id, record::id(workspace_id)) AND $before.deleted_at = NONE AND $after.deleted_at != NONE AND $after.deleted_receipt_event_id != NONE AND $before.rich_document_id = $after.rich_document_id AND $before.workspace_id = $after.workspace_id AND $before.document_id = $after.document_id AND $before.title = $after.title AND $before.schema_version = $after.schema_version AND $before.doc_version = $after.doc_version AND $before.content_json = $after.content_json AND $before.content_sha256 = $after.content_sha256 AND $before.crdt_document_id = $after.crdt_document_id AND $before.crdt_snapshot_id = $after.crdt_snapshot_id AND $before.promotion_receipt_event_id = $after.promotion_receipt_event_id AND $before.project_ref = $after.project_ref AND $before.folder_ref = $after.folder_ref AND $before.authority_label = $after.authority_label AND $before.owner_actor_kind = $after.owner_actor_kind AND $before.owner_actor_id = $after.owner_actor_id AND $before.created_at = $after.created_at AND $before.created_in_session_id = $after.created_in_session_id)
                FOR delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_rich_documents SCHEMAFULL
    PERMISSIONS FOR select WHERE (deleted_at = NONE AND (fn::mt109_source_read('rich_document', rich_document_id, record::id(workspace_id), 'workspace', record::id(workspace_id)) OR fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'read', 'fs.read'))) OR (deleted_at != NONE AND fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write'))
                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND deleted_at = NONE AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')
                FOR update WHERE (fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write') AND $before.deleted_at = NONE AND $after.deleted_at = NONE AND $before.deleted_receipt_event_id = $after.deleted_receipt_event_id) OR (fn::mt120_document_delete(rich_document_id, record::id(workspace_id)) AND $before.deleted_at = NONE AND $after.deleted_at != NONE AND $after.deleted_receipt_event_id != NONE AND $after.deleted_receipt_event_id.event_type = 'KNOWLEDGE_RICH_DOCUMENT_DELETED' AND $after.deleted_receipt_event_id.aggregate_id = rich_document_id AND $after.deleted_receipt_event_id.authority_session_id = $auth.id AND array::len($after.projection_refs) = array::len($before.projection_refs) + 1 AND array::slice($after.projection_refs, 0, array::len($before.projection_refs)) = $before.projection_refs AND $before.rich_document_id = $after.rich_document_id AND $before.workspace_id = $after.workspace_id AND $before.document_id = $after.document_id AND $before.title = $after.title AND $before.schema_version = $after.schema_version AND $before.doc_version = $after.doc_version AND $before.content_json = $after.content_json AND $before.content_sha256 = $after.content_sha256 AND $before.crdt_document_id = $after.crdt_document_id AND $before.crdt_snapshot_id = $after.crdt_snapshot_id AND $before.promotion_receipt_event_id = $after.promotion_receipt_event_id AND $before.project_ref = $after.project_ref AND $before.folder_ref = $after.folder_ref AND $before.authority_label = $after.authority_label AND $before.owner_actor_kind = $after.owner_actor_kind AND $before.owner_actor_id = $after.owner_actor_id AND $before.created_at = $after.created_at AND $before.created_in_session_id = $after.created_in_session_id)
                FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_sources SCHEMAFULL
    PERMISSIONS FOR select WHERE source_kind = 'file' AND fn::mt109_source_read('knowledge_source', source_id, record::id(workspace_id), 'workspace', record::id(workspace_id))
                FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_sources SCHEMAFULL
    PERMISSIONS FOR select WHERE source_kind = 'file' AND fn::mt109_source_read('knowledge_source', source_id, record::id(workspace_id), 'workspace', record::id(workspace_id))
                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND source_kind = 'file' AND (root_id = NONE OR root_id.workspace_id = workspace_id) AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'memory.propose') FOR update WHERE fn::mt109_has_grant('knowledge_source', source_id, 'update', 'memory.propose') AND $before.source_id = $after.source_id AND $before.workspace_id = $after.workspace_id AND $before.root_id = $after.root_id AND $before.source_kind = $after.source_kind AND $before.relative_path = $after.relative_path FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_code_files SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_source_read('knowledge_code_file', code_file_id, record::id(workspace_id), 'knowledge_source', record::id(source_id)) AND fn::mt109_source_read('knowledge_source', record::id(source_id), record::id(workspace_id), 'workspace', record::id(workspace_id)) AND source_id.workspace_id = workspace_id AND source_id.source_kind = 'file'
                FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_code_files SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_source_read('knowledge_code_file', code_file_id, record::id(workspace_id), 'knowledge_source', record::id(source_id)) AND fn::mt109_source_read('knowledge_source', record::id(source_id), record::id(workspace_id), 'workspace', record::id(workspace_id)) AND source_id.workspace_id = workspace_id AND source_id.source_kind = 'file'
                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND source_id.workspace_id = workspace_id AND source_id.source_kind = 'file' AND fn::mt109_has_grant('knowledge_source', record::id(source_id), 'create', 'memory.propose') FOR update WHERE fn::mt109_has_grant('knowledge_code_file', code_file_id, 'update', 'memory.propose') AND $before.code_file_id = $after.code_file_id AND $before.workspace_id = $after.workspace_id AND $before.source_id = $after.source_id FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE protected_resources TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE
    lifecycle_state = 'active'
    AND owner_account_id = $auth.account_id
    AND access_space_id = $auth.access_space_id
    AND owner_account_id.status = 'enabled'
    AND created_by_principal_id.status = 'enabled'
    AND access_space_id.status = 'active'
    AND array::len((SELECT id FROM resource_grants WHERE resource_id = $parent.id AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id)) > 0,
  FOR create WHERE fn::mt120_resource_create($this) FOR update WHERE fn::mt109_live_session() AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id AND (fn::mt109_has_grant(resource_kind, external_resource_id, 'create', 'fs.write') OR fn::mt109_has_grant(resource_kind, external_resource_id, 'update', 'fs.write') OR fn::mt109_has_grant(resource_kind, external_resource_id, 'delete', 'fs.write') OR fn::mt109_has_grant(resource_kind, external_resource_id, 'read', 'fr.read')) AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.resource_kind = $after.resource_kind AND $before.external_resource_id = $after.external_resource_id AND $before.owner_account_id = $after.owner_account_id AND $before.created_by_principal_id = $after.created_by_principal_id AND $before.created_in_session_id = $after.created_in_session_id AND $before.access_space_id = $after.access_space_id AND $before.parent_resource_id = $after.parent_resource_id AND $before.schema_version = $after.schema_version AND $before.lifecycle_state = $after.lifecycle_state AND $before.policy_version = $after.policy_version AND $before.classification = $after.classification AND $before.storage_locator_hash = $after.storage_locator_hash AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at AND $before.creator_grant_id = $after.creator_grant_id FOR delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE protected_resources TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE
    lifecycle_state = 'active'
    AND owner_account_id = $auth.account_id
    AND access_space_id = $auth.access_space_id
    AND owner_account_id.status = 'enabled'
    AND created_by_principal_id.status = 'enabled'
    AND access_space_id.status = 'active'
    AND array::len((SELECT id FROM resource_grants WHERE resource_id = $parent.id AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id)) > 0,
  FOR create WHERE fn::mt120_resource_create($this) FOR update WHERE fn::mt109_live_session() AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id AND (fn::mt109_has_grant(resource_kind, external_resource_id, 'create', 'fs.write') OR fn::mt109_has_grant(resource_kind, external_resource_id, 'update', 'fs.write') OR fn::mt109_has_grant(resource_kind, external_resource_id, 'delete', 'fs.write') OR fn::mt109_has_grant(resource_kind, external_resource_id, 'read', 'fr.read') OR fn::mt109_has_grant(resource_kind, external_resource_id, 'create', 'memory.propose') OR fn::mt109_has_grant(resource_kind, external_resource_id, 'update', 'memory.propose') OR fn::mt109_has_grant(resource_kind, external_resource_id, 'delete', 'memory.propose')) AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.resource_kind = $after.resource_kind AND $before.external_resource_id = $after.external_resource_id AND $before.owner_account_id = $after.owner_account_id AND $before.created_by_principal_id = $after.created_by_principal_id AND $before.created_in_session_id = $after.created_in_session_id AND $before.access_space_id = $after.access_space_id AND $before.parent_resource_id = $after.parent_resource_id AND $before.schema_version = $after.schema_version AND $before.lifecycle_state = $after.lifecycle_state AND $before.policy_version = $after.policy_version AND $before.classification = $after.classification AND $before.storage_locator_hash = $after.storage_locator_hash AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at AND $before.creator_grant_id = $after.creator_grant_id FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE resource_grants TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE
    status = 'active'
    AND account_id = $auth.account_id
    AND principal_id = $auth.principal_id
    AND access_space_id = $auth.access_space_id,
  FOR create WHERE fn::mt120_creator_grant($this) FOR update WHERE fn::mt109_live_session() AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND policy_version <= $auth.policy_version  AND delegation_chain = $auth.delegation_chain AND resource_id.lifecycle_state = 'active' AND resource_id.owner_account_id = $auth.account_id AND resource_id.access_space_id = $auth.access_space_id AND resource_id.created_by_principal_id.status = 'enabled' AND resource_id.policy_version <= policy_version AND ((capability_ids CONTAINS 'fs.write' AND (actions CONTAINS 'create' OR actions CONTAINS 'update' OR actions CONTAINS 'delete') AND ($auth.delegated_capabilities CONTAINS '*' OR $auth.delegated_capabilities CONTAINS 'fs.write') AND ($auth.principal_id.delegated_capabilities CONTAINS '*' OR $auth.principal_id.delegated_capabilities CONTAINS 'fs.write')) OR (capability_ids CONTAINS 'fr.read' AND actions CONTAINS 'read' AND ($auth.delegated_capabilities CONTAINS '*' OR $auth.delegated_capabilities CONTAINS 'fr.read') AND ($auth.principal_id.delegated_capabilities CONTAINS '*' OR $auth.principal_id.delegated_capabilities CONTAINS 'fr.read'))) AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.account_id = $after.account_id AND $before.principal_id = $after.principal_id AND $before.access_space_id = $after.access_space_id AND $before.resource_id = $after.resource_id AND $before.actions = $after.actions AND $before.capability_ids = $after.capability_ids AND $before.delegation_chain = $after.delegation_chain AND $before.status = $after.status AND $before.grant_version = $after.grant_version AND $before.policy_version = $after.policy_version AND $before.expires_at = $after.expires_at AND $before.revoked_at = $after.revoked_at AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at FOR delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE resource_grants TYPE NORMAL SCHEMAFULL
  PERMISSIONS FOR select WHERE
    status = 'active'
    AND account_id = $auth.account_id
    AND principal_id = $auth.principal_id
    AND access_space_id = $auth.access_space_id,
  FOR create WHERE fn::mt120_creator_grant($this) FOR update WHERE fn::mt109_live_session() AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now()) AND policy_version <= $auth.policy_version  AND delegation_chain = $auth.delegation_chain AND resource_id.lifecycle_state = 'active' AND resource_id.owner_account_id = $auth.account_id AND resource_id.access_space_id = $auth.access_space_id AND resource_id.created_by_principal_id.status = 'enabled' AND resource_id.policy_version <= policy_version AND ((capability_ids CONTAINS 'fs.write' AND (actions CONTAINS 'create' OR actions CONTAINS 'update' OR actions CONTAINS 'delete') AND ($auth.delegated_capabilities CONTAINS '*' OR $auth.delegated_capabilities CONTAINS 'fs.write') AND ($auth.principal_id.delegated_capabilities CONTAINS '*' OR $auth.principal_id.delegated_capabilities CONTAINS 'fs.write')) OR (capability_ids CONTAINS 'memory.propose' AND (actions CONTAINS 'create' OR actions CONTAINS 'update' OR actions CONTAINS 'delete') AND ($auth.delegated_capabilities CONTAINS '*' OR $auth.delegated_capabilities CONTAINS 'memory.propose') AND ($auth.principal_id.delegated_capabilities CONTAINS '*' OR $auth.principal_id.delegated_capabilities CONTAINS 'memory.propose')) OR (capability_ids CONTAINS 'fr.read' AND actions CONTAINS 'read' AND ($auth.delegated_capabilities CONTAINS '*' OR $auth.delegated_capabilities CONTAINS 'fr.read') AND ($auth.principal_id.delegated_capabilities CONTAINS '*' OR $auth.principal_id.delegated_capabilities CONTAINS 'fr.read'))) AND $after.authorization_touch_nonce = ($before.authorization_touch_nonce ?? 0) + 1 AND $before.account_id = $after.account_id AND $before.principal_id = $after.principal_id AND $before.access_space_id = $after.access_space_id AND $before.resource_id = $after.resource_id AND $before.actions = $after.actions AND $before.capability_ids = $after.capability_ids AND $before.delegation_chain = $after.delegation_chain AND $before.status = $after.status AND $before.grant_version = $after.grant_version AND $before.policy_version = $after.policy_version AND $before.expires_at = $after.expires_at AND $before.revoked_at = $after.revoked_at AND $before.created_at = $after.created_at AND $before.updated_at = $after.updated_at FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_source_roots SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_source_roots SCHEMAFULL PERMISSIONS FOR select WHERE created_in_session_id != NONE AND created_in_session_id.account_id = $auth.account_id AND created_in_session_id.access_space_id = $auth.access_space_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'memory.read') FOR create WHERE created_in_session_id = $auth.id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'memory.propose') FOR update WHERE created_in_session_id != NONE AND created_in_session_id.account_id = $auth.account_id AND created_in_session_id.access_space_id = $auth.access_space_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'memory.propose') AND $before.workspace_id = $after.workspace_id AND $before.root_id = $after.root_id AND $before.repo_relative_path = $after.repo_relative_path FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_index_runs SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_index_runs SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_index_run_access($this, false) FOR create WHERE created_in_session_id = $auth.id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'memory.propose') AND fn::mt120_index_run_access($this, true) AND actor_id = $auth.principal_id.actor_id AND actor_kind = $auth.principal_id.actor_kind AND start_receipt_event_id.authority_session_id = $auth.id FOR update WHERE fn::mt120_index_run_access($before, true) AND fn::mt120_index_run_access($after, true) AND $before.workspace_id = $after.workspace_id AND $before.root_id = $after.root_id AND $before.actor_id = $after.actor_id AND $before.actor_kind = $after.actor_kind AND $before.start_receipt_event_id = $after.start_receipt_event_id FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_spans SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_index_source_read(source_id, source_id.workspace_id) FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_spans SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_index_source_read(source_id, source_id.workspace_id) FOR create WHERE fn::mt120_index_source_write(source_id, source_id.workspace_id) FOR update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_entities SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_entity_read(id) FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_entities SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_entity_read(id) FOR create WHERE fn::mt120_entity_write(id, primary_source_id, workspace_id) FOR update WHERE fn::mt120_entity_write(id, primary_source_id, workspace_id) AND fn::mt120_entity_write($before.id, $before.primary_source_id, $before.workspace_id) AND $before.workspace_id = $after.workspace_id AND $before.entity_kind = $after.entity_kind AND $before.entity_key = $after.entity_key FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_entity_spans SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_entity_read(entity_id) AND fn::mt120_index_source_read(span_id.source_id, entity_id.workspace_id) FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_entity_spans SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_entity_read(entity_id) AND fn::mt120_index_source_read(span_id.source_id, entity_id.workspace_id) FOR create, delete WHERE fn::mt120_entity_write(entity_id, entity_id.primary_source_id, entity_id.workspace_id) AND fn::mt120_index_source_write(span_id.source_id, entity_id.workspace_id) FOR update NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_edges SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_edge_read(id) FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_edges SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_edge_read(id) FOR create WHERE fn::mt120_edge_write(id, source_entity_id, target_entity_id, workspace_id) FOR update WHERE fn::mt120_edge_write(id, source_entity_id, target_entity_id, workspace_id) AND $before.workspace_id = $after.workspace_id AND $before.source_entity_id = $after.source_entity_id AND $before.target_entity_id = $after.target_entity_id AND $before.relationship_id = $after.relationship_id FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_edge_spans SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_edge_read(edge_id) AND fn::mt120_index_source_read(span_id.source_id, edge_id.workspace_id) FOR create, update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_edge_spans SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_edge_read(edge_id) AND fn::mt120_index_source_read(span_id.source_id, edge_id.workspace_id) FOR create, delete WHERE fn::mt120_edge_write(edge_id, edge_id.source_entity_id, edge_id.target_entity_id, edge_id.workspace_id) AND fn::mt120_index_source_write(span_id.source_id, edge_id.workspace_id) FOR update NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_ingestion_receipts SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_ingestion_receipts SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_index_source_read(source_id, workspace_id) FOR create WHERE fn::mt120_index_source_write(source_id, workspace_id) AND receipt_event_id != NONE AND receipt_event_id.authority_session_id = $auth.id AND receipt_event_id.payload.workspace_id = record::id(workspace_id) FOR update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_ingestion_spans SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_ingestion_spans SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_index_source_read(source_id, workspace_id) AND receipt_id.source_id = source_id AND receipt_id.workspace_id = workspace_id FOR create WHERE fn::mt120_index_source_write(source_id, workspace_id) AND receipt_id.source_id = source_id AND receipt_id.workspace_id = workspace_id FOR update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_ingestion_repair_queue SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_ingestion_repair_queue SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_index_source_read(source_id, workspace_id) FOR create WHERE fn::mt120_index_source_write(source_id, workspace_id) FOR update WHERE fn::mt120_index_source_write(source_id, workspace_id) AND $before.workspace_id = $after.workspace_id AND $before.source_id = $after.source_id FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_code_repair_queue SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_code_repair_queue SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_index_source_read(source_id, workspace_id) FOR create WHERE fn::mt120_index_source_write(source_id, workspace_id) FOR update WHERE fn::mt120_index_source_write(source_id, workspace_id) AND $before.workspace_id = $after.workspace_id AND $before.source_id = $after.source_id FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_ingestion_root_policies SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_ingestion_root_policies SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'memory.propose') FOR create, update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_ingestion_policy_decisions SCHEMAFULL PERMISSIONS NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_ingestion_policy_decisions SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'memory.read') AND receipt_event_id.authority_session_id.account_id = $auth.account_id AND receipt_event_id.authority_session_id.access_space_id = $auth.access_space_id FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'memory.propose') AND receipt_event_id.authority_session_id = $auth.id AND receipt_event_id.source_component = 'knowledge_ingestion' AND receipt_event_id.payload.kind = 'root_registration_policy_decision' AND receipt_event_id.payload.workspace_id = record::id(workspace_id) AND receipt_event_id.payload.candidate_path = candidate_path AND receipt_event_id.payload.verdict = verdict AND actor_id = $auth.principal_id.actor_id AND actor_kind = $auth.principal_id.actor_kind FOR update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL
    PERMISSIONS FOR select WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false)
                FOR create WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true)
                FOR update, delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL
    PERMISSIONS FOR select WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_index_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false)
                FOR create WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_index_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true)
                FOR update, delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_sources SCHEMAFULL
    PERMISSIONS FOR select WHERE source_kind = 'file' AND fn::mt109_source_read('knowledge_source', source_id, record::id(workspace_id), 'workspace', record::id(workspace_id))
                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND source_kind = 'file' AND (root_id = NONE OR root_id.workspace_id = workspace_id) AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'memory.propose') FOR update WHERE fn::mt109_has_grant('knowledge_source', source_id, 'update', 'memory.propose') AND $before.source_id = $after.source_id AND $before.workspace_id = $after.workspace_id AND $before.root_id = $after.root_id AND $before.source_kind = $after.source_kind AND $before.relative_path = $after.relative_path FOR delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_sources SCHEMAFULL
    PERMISSIONS FOR select WHERE source_kind = 'file' AND fn::mt109_source_read('knowledge_source', source_id, record::id(workspace_id), 'workspace', record::id(workspace_id))
                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND source_kind = 'file' AND (root_id = NONE OR (root_id.workspace_id = workspace_id AND root_id.created_in_session_id != NONE AND root_id.created_in_session_id.account_id = $auth.account_id AND root_id.created_in_session_id.access_space_id = $auth.access_space_id)) AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'memory.propose') FOR update WHERE fn::mt109_has_grant('knowledge_source', source_id, 'update', 'memory.propose') AND $before.source_id = $after.source_id AND $before.workspace_id = $after.workspace_id AND $before.root_id = $after.root_id AND $before.source_kind = $after.source_kind AND $before.relative_path = $after.relative_path FOR delete NONE;"#,
    ),
    (
        r#"DEFINE TABLE OVERWRITE knowledge_index_runs SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_index_run_access($this, false) FOR create WHERE created_in_session_id = $auth.id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'memory.propose') AND fn::mt120_index_run_access($this, true) AND actor_id = $auth.principal_id.actor_id AND actor_kind = $auth.principal_id.actor_kind AND start_receipt_event_id.authority_session_id = $auth.id FOR update WHERE fn::mt120_index_run_access($before, true) AND fn::mt120_index_run_access($after, true) AND $before.workspace_id = $after.workspace_id AND $before.root_id = $after.root_id AND $before.actor_id = $after.actor_id AND $before.actor_kind = $after.actor_kind AND $before.start_receipt_event_id = $after.start_receipt_event_id FOR delete NONE;"#,
        r#"DEFINE TABLE OVERWRITE knowledge_index_runs SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_index_run_access($this, false) FOR create WHERE created_in_session_id = $auth.id AND (root_id = NONE OR (root_id.workspace_id = workspace_id AND root_id.created_in_session_id != NONE AND root_id.created_in_session_id.account_id = $auth.account_id AND root_id.created_in_session_id.access_space_id = $auth.access_space_id)) AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'memory.propose') AND fn::mt120_index_run_access($this, true) AND actor_id = $auth.principal_id.actor_id AND actor_kind = $auth.principal_id.actor_kind AND start_receipt_event_id.authority_session_id = $auth.id FOR update WHERE fn::mt120_index_run_access($before, true) AND fn::mt120_index_run_access($after, true) AND $before.workspace_id = $after.workspace_id AND $before.root_id = $after.root_id AND $before.actor_id = $after.actor_id AND $before.actor_kind = $after.actor_kind AND $before.start_receipt_event_id = $after.start_receipt_event_id FOR delete NONE;"#,
    ),
];
const RECORD_USER_PRODUCER_BLOCK: &str = r#"-- RECORD_USER_PRODUCER_BEGIN
DEFINE FIELD OVERWRITE created_in_session_id ON TABLE knowledge_sources TYPE option<record<authenticated_sessions>> PERMISSIONS FOR select, create FULL FOR update NONE;
DEFINE FIELD OVERWRITE created_in_session_id ON TABLE knowledge_code_files TYPE option<record<authenticated_sessions>> PERMISSIONS FOR select, create FULL FOR update NONE;
DEFINE FIELD OVERWRITE created_in_session_id ON TABLE workspaces TYPE option<record<authenticated_sessions>> PERMISSIONS FOR select, create FULL FOR update NONE;
DEFINE FIELD OVERWRITE created_in_session_id ON TABLE knowledge_rich_documents TYPE option<record<authenticated_sessions>> PERMISSIONS FOR select, create FULL FOR update NONE;
DEFINE FIELD OVERWRITE creator_grant_id ON TABLE protected_resources TYPE option<record<resource_grants>> PERMISSIONS FOR select, create FULL FOR update NONE;
DEFINE FIELD OVERWRITE authorization_touch_nonce ON TABLE authenticated_sessions TYPE int DEFAULT 0 ASSERT $value >= 0;
DEFINE FIELD OVERWRITE authorization_touch_nonce ON TABLE local_accounts TYPE int DEFAULT 0 ASSERT $value >= 0;
DEFINE FIELD OVERWRITE authorization_touch_nonce ON TABLE principals TYPE int DEFAULT 0 ASSERT $value >= 0;
DEFINE FIELD OVERWRITE authorization_touch_nonce ON TABLE access_spaces TYPE int DEFAULT 0 ASSERT $value >= 0;
DEFINE FIELD OVERWRITE authorization_touch_nonce ON TABLE protected_resources TYPE int DEFAULT 0 ASSERT $value >= 0;
DEFINE FIELD OVERWRITE authorization_touch_nonce ON TABLE resource_grants TYPE int DEFAULT 0 ASSERT $value >= 0;
DEFINE FUNCTION OVERWRITE fn::mt120_workspace_create($session: option<record<authenticated_sessions>>) {
    RETURN fn::mt109_live_session() AND $session = $auth.id
        AND $auth.account_id.account_role = 'Owner'
        AND $auth.principal_id.principal_kind = 'human_account'
        AND ($auth.delegated_capabilities CONTAINS '*' OR $auth.delegated_capabilities CONTAINS 'fs.write')
        AND ($auth.principal_id.delegated_capabilities CONTAINS '*' OR $auth.principal_id.delegated_capabilities CONTAINS 'fs.write');
};
DEFINE FUNCTION OVERWRITE fn::mt120_resource_create($row: object) {
    IF !fn::mt109_live_session() OR $row.created_in_session_id != $auth.id
        OR $row.owner_account_id != $auth.account_id OR $row.created_by_principal_id != $auth.principal_id
        OR $row.access_space_id != $auth.access_space_id OR $row.lifecycle_state != 'active'
        OR $row.classification != 'account_private' OR $row.schema_version != 1
        OR $row.policy_version != $auth.policy_version OR $row.creator_grant_id = NONE
        OR record::exists($row.creator_grant_id) { RETURN false; };
    IF $row.resource_kind = 'workspace' {
        RETURN fn::mt120_workspace_create($row.created_in_session_id)
            AND $row.parent_resource_id = NONE
            AND type::record('workspaces', $row.external_resource_id).created_in_session_id = $auth.id;
    };
    IF $row.resource_kind = 'rich_document' {
        LET $doc = type::record('knowledge_rich_documents', $row.external_resource_id);
        RETURN $doc.created_in_session_id = $auth.id
            AND $row.parent_resource_id.resource_kind = 'workspace'
            AND $row.parent_resource_id.external_resource_id = record::id($doc.workspace_id)
            AND $row.parent_resource_id.owner_account_id = $auth.account_id
            AND $row.parent_resource_id.access_space_id = $auth.access_space_id
            AND fn::mt109_has_workspace_access(record::id($doc.workspace_id), 'create', 'fs.write');
    };
    IF $row.resource_kind = 'loom_block' {
        LET $block = type::record('loom_blocks', $row.external_resource_id);
        RETURN $block.created_in_session_id = $auth.id AND $block.source_rich_document_id = NONE
            AND $block.content_type IN ['note', 'file', 'annotated_file', 'tag_hub', 'journal', 'canvas']
            AND $row.parent_resource_id.resource_kind = 'workspace'
            AND $row.parent_resource_id.external_resource_id = record::id($block.workspace_id)
            AND $row.parent_resource_id.owner_account_id = $auth.account_id
            AND $row.parent_resource_id.access_space_id = $auth.access_space_id
            AND fn::mt109_has_workspace_access(record::id($block.workspace_id), 'create', 'fs.write');
    };
    IF $row.resource_kind = 'knowledge_source' {
        LET $source = type::record('knowledge_sources', $row.external_resource_id);
        RETURN $source.created_in_session_id = $auth.id AND $source.source_kind IN ['file', 'rich_document']
            AND $row.parent_resource_id.resource_kind = 'workspace'
            AND $row.parent_resource_id.external_resource_id = record::id($source.workspace_id)
            AND $row.parent_resource_id.owner_account_id = $auth.account_id
            AND $row.parent_resource_id.access_space_id = $auth.access_space_id
            AND fn::mt109_has_workspace_access(record::id($source.workspace_id), 'create', 'memory.propose');
    };
    IF $row.resource_kind = 'knowledge_code_file' {
        LET $file = type::record('knowledge_code_files', $row.external_resource_id);
        RETURN $file.created_in_session_id = $auth.id AND $file.source_id.workspace_id = $file.workspace_id
            AND $file.source_id.source_kind = 'file' AND $row.parent_resource_id.resource_kind = 'knowledge_source'
            AND $row.parent_resource_id.external_resource_id = record::id($file.source_id)
            AND $row.parent_resource_id.owner_account_id = $auth.account_id
            AND $row.parent_resource_id.access_space_id = $auth.access_space_id
            AND fn::mt109_has_grant('knowledge_source', record::id($file.source_id), 'create', 'memory.propose');
    };
    RETURN $row.resource_kind IN ['flight_recorder', 'memory_pack', 'memory_proposal', 'memory_commit_report', 'memory_item', 'memory_item_count']
        AND $row.parent_resource_id.resource_kind = 'workspace'
        AND $row.parent_resource_id.created_in_session_id = $auth.id
        AND $row.parent_resource_id.owner_account_id = $auth.account_id
        AND $row.parent_resource_id.access_space_id = $auth.access_space_id
        AND $row.parent_resource_id.external_resource_id = $row.external_resource_id
        AND type::record('workspaces', $row.external_resource_id).created_in_session_id = $auth.id;
};
DEFINE FUNCTION OVERWRITE fn::mt120_creator_grant($row: object) {
    RETURN fn::mt109_live_session() AND $row.id = $row.resource_id.creator_grant_id
        AND $row.resource_id.created_in_session_id = $auth.id
        AND $row.resource_id.owner_account_id = $auth.account_id
        AND $row.resource_id.created_by_principal_id = $auth.principal_id
        AND $row.resource_id.access_space_id = $auth.access_space_id
        AND $row.resource_id.lifecycle_state = 'active'
        AND $row.account_id = $auth.account_id AND $row.principal_id = $auth.principal_id
        AND $row.access_space_id = $auth.access_space_id AND $row.delegation_chain = $auth.delegation_chain
        AND $row.status = 'active' AND $row.grant_version = 1
        AND $row.revoked_at = NONE AND $row.expires_at = NONE
        AND $row.resource_id.policy_version <= $row.policy_version AND $row.policy_version <= $auth.policy_version
        AND ($auth.delegated_capabilities CONTAINS '*' OR $auth.delegated_capabilities CONTAINSALL $row.capability_ids)
        AND ($auth.principal_id.delegated_capabilities CONTAINS '*' OR $auth.principal_id.delegated_capabilities CONTAINSALL $row.capability_ids)
        AND (($row.resource_id.resource_kind = 'workspace'
             AND ['create','read','update','delete'] CONTAINSALL $row.actions
             AND ['fs.read','fs.write','fr.read','fr.ingest.runtime_chat','fr.ingest.native_editor','memory.read','memory.propose','memory.review','memory.commit'] CONTAINSALL $row.capability_ids)
          OR ($row.resource_id.resource_kind IN ['memory_pack','memory_proposal','memory_commit_report','memory_item','memory_item_count'] AND ['create','read','update','delete'] CONTAINSALL $row.actions AND ['memory.read','memory.propose','memory.review','memory.commit','fs.write'] CONTAINSALL $row.capability_ids AND $row.actions CONTAINS 'delete' AND $row.capability_ids CONTAINS 'fs.write')
          OR ($row.resource_id.resource_kind = 'rich_document' AND ['create','read','update','delete'] CONTAINSALL $row.actions AND ['fs.read','fs.write'] CONTAINSALL $row.capability_ids)
          OR ($row.resource_id.resource_kind = 'loom_block' AND ['create','read','update','delete'] CONTAINSALL $row.actions AND ['fs.read','fs.write'] CONTAINSALL $row.capability_ids)
          OR ($row.resource_id.resource_kind IN ['knowledge_source','knowledge_code_file'] AND ['create','read','update','delete'] CONTAINSALL $row.actions AND ['memory.read','memory.propose','fs.write'] CONTAINSALL $row.capability_ids AND ((!(($row.actions CONTAINS 'delete') OR ($row.capability_ids CONTAINS 'fs.write'))) OR (($row.capability_ids CONTAINS 'fs.write') AND fn::mt109_has_grant($row.resource_id.parent_resource_id.resource_kind, $row.resource_id.parent_resource_id.external_resource_id, 'delete', 'fs.write'))))
          OR ($row.resource_id.resource_kind = 'flight_recorder' AND ['create','read'] CONTAINSALL $row.actions
             AND ['fr.read','fr.ingest.runtime_chat','fr.ingest.native_editor'] CONTAINSALL $row.capability_ids));
};
DEFINE FUNCTION OVERWRITE fn::mt120_workspace_delete($external: string) {
    IF !fn::mt109_has_workspace_access($external, 'delete', 'fs.write') { RETURN false; };
    LET $workspace = type::record('workspaces', $external);
    LET $account = $auth.account_id;
    LET $principal = $auth.principal_id;
    LET $space = $auth.access_space_id;
    LET $live = $auth;
    LET $resource = (SELECT VALUE id FROM protected_resources WHERE resource_kind = 'workspace'
        AND external_resource_id = $external AND owner_account_id = $account AND access_space_id = $space
        AND lifecycle_state = 'active')[0];
    IF $resource = NONE OR !record::exists($workspace) { RETURN false; };
LET $resources = SELECT * FROM protected_resources WHERE id = $resource
    OR parent_resource_id = $resource OR parent_resource_id.parent_resource_id = $resource;
FOR $owned IN $resources {
    IF $owned.owner_account_id != $account OR $owned.access_space_id != $space { RETURN false; };
    IF $owned.policy_version > $live.policy_version OR $owned.created_by_principal_id.status != 'enabled'
        OR $owned.lifecycle_state != 'active' { RETURN false; };
    IF $owned.resource_kind != 'flight_recorder' {
        LET $child_grants = SELECT id FROM resource_grants WHERE resource_id = $owned.id AND account_id = $account
            AND principal_id = $principal AND access_space_id = $space AND status = 'active' AND revoked_at = NONE
            AND (expires_at = NONE OR expires_at > time::now()) AND delegation_chain = $live.delegation_chain
            AND actions CONTAINS 'delete' AND capability_ids CONTAINS 'fs.write' AND resource_id.policy_version <= policy_version AND policy_version <= $live.policy_version;
        IF array::len($child_grants) = 0 { RETURN false; };
    } ELSE {
        IF $owned.parent_resource_id != $resource OR $owned.external_resource_id != $external { RETURN false; };
    };

    IF array::len(SELECT id FROM protected_resources WHERE parent_resource_id = $owned.id AND id NOT IN $resources.id) > 0 {
        RETURN false;
    };
};
FOR $document IN (SELECT rich_document_id FROM knowledge_rich_documents WHERE workspace_id = $workspace) {
    IF array::len(SELECT id FROM protected_resources WHERE resource_kind = 'rich_document'
        AND external_resource_id = $document.rich_document_id AND parent_resource_id = $resource
        AND owner_account_id = $account AND access_space_id = $space AND lifecycle_state = 'active') != 1 {
        RETURN false;
    };
};
FOR $block IN (SELECT block_id, source_rich_document_id, content_type, content_hash FROM loom_blocks WHERE workspace_id = $workspace) {
    IF $block.source_rich_document_id != NONE {
        IF record::id($block.source_rich_document_id) != $block.block_id OR $block.content_type != 'note'
            OR $block.source_rich_document_id.workspace_id != $workspace
            OR $block.content_hash != $block.source_rich_document_id.content_sha256
            OR array::len(SELECT id FROM protected_resources WHERE resource_kind = 'rich_document'
                AND external_resource_id = $block.block_id AND parent_resource_id = $resource
                AND owner_account_id = $account AND access_space_id = $space AND lifecycle_state = 'active') != 1 {
            RETURN false;
        };
    } ELSE {
        IF array::len(SELECT id FROM protected_resources WHERE resource_kind = 'loom_block' AND external_resource_id = $block.block_id
            AND id IN $resources.id AND owner_account_id = $account AND access_space_id = $space AND lifecycle_state = 'active') != 1 {
            RETURN false;
        };
    };
};
-- Legacy generic sources have no account-bound resource kind in this producer; never delete them by workspace membership alone.
IF array::len(SELECT id FROM documents WHERE workspace_id = $workspace) > 0
    OR array::len(SELECT id FROM assets WHERE workspace_id = $workspace) > 0
    OR array::len(SELECT id FROM canvases WHERE workspace_id = $workspace) > 0 {
    RETURN false;
};
IF array::len(SELECT id FROM atelier_intake_item_loom_projection WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM ai_bronze_records WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM ai_silver_records WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM assets WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM blocks WHERE document_id IN (SELECT VALUE id FROM documents WHERE workspace_id = $workspace)) > 0 { RETURN false; };
IF array::len(SELECT id FROM calendar_activity_spans WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM calendar_events WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM calendar_sources WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM canvas_edges WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) > 0 { RETURN false; };
IF array::len(SELECT id FROM canvas_nodes WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) > 0 { RETURN false; };
IF array::len(SELECT id FROM canvases WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM documents WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_claim_conflicts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_claim_spans WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_claims WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_code_scip_imports WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_context_bundle_items WHERE bundle_id IN (SELECT VALUE id FROM knowledge_context_bundles WHERE workspace_id = $workspace)) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_context_bundles WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_debug_breakpoints WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_bridge_decisions WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_conflict_detection_findings WHERE job_id IN (SELECT VALUE id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace)) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_conflict_resolution_jobs WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_facts WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_ontology_aliases WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_ontology_terms WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_passages WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_passage_evidence WHERE passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace)) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_quick_switcher_recents WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_retrieval_traces WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_semantic_catalog_entries WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_wiki_projections WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_ai_suggestions WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_canvas_boards WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_canvas_placements WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_canvas_visual_edges WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_collection_members WHERE collection_id IN (SELECT VALUE id FROM loom_collections WHERE workspace_id = $workspace)) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_collections WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_folder_members WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_folders WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_wiki_overlays WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM media_asset_tiers WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM stage_capture_artifacts WHERE workspace_id = $workspace) > 0 { RETURN false; };
IF array::len(SELECT id FROM documents WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM blocks WHERE document_id IN (SELECT VALUE id FROM documents WHERE workspace_id = $workspace) AND (document_id IN (SELECT VALUE id FROM documents WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM canvases WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM canvas_nodes WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace) AND (canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM canvas_edges WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace) AND (canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM canvas_edges WHERE from_node_id IN (SELECT VALUE id FROM canvas_nodes WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) AND (canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM canvas_edges WHERE to_node_id IN (SELECT VALUE id FROM canvas_nodes WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) AND (canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM ai_bronze_records WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM ai_silver_records WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM ai_silver_records WHERE bronze_ref IN (SELECT VALUE id FROM ai_bronze_records WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM assets WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_blocks WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_edges WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_edges WHERE source_block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_edges WHERE target_block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM calendar_sources WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM calendar_events WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM calendar_events WHERE source_id IN (SELECT VALUE id FROM calendar_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_source_roots WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_sources WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_sources WHERE root_id IN (SELECT VALUE id FROM knowledge_source_roots WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_sources WHERE asset_id IN (SELECT VALUE id FROM assets WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_sources WHERE loom_block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_sources WHERE document_id IN (SELECT VALUE id FROM documents WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_index_runs WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_spans WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_entities WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_entity_spans WHERE entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_edges WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_edges WHERE source_entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_edges WHERE target_entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_edge_spans WHERE edge_id IN (SELECT VALUE id FROM knowledge_edges WHERE workspace_id = $workspace) AND (edge_id IN (SELECT VALUE id FROM knowledge_edges WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_claims WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_claim_spans WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_claim_conflicts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_claim_conflicts WHERE conflicting_claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_passages WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_passage_evidence WHERE passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace) AND (passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_passage_evidence WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_passage_evidence WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_wiki_projections WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_rich_documents WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_rich_document_title_anchors WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_rich_document_versions WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_editor_code_nodes WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_context_bundles WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_context_bundle_items WHERE bundle_id IN (SELECT VALUE id FROM knowledge_context_bundles WHERE workspace_id = $workspace) AND (bundle_id IN (SELECT VALUE id FROM knowledge_context_bundles WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_retrieval_traces WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_idempotency_keys WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_ingestion_root_policies WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_ingestion_policy_decisions WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_ingestion_receipts WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_ingestion_receipts WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_ingestion_spans WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_ingestion_spans WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_ingestion_spans WHERE receipt_id IN (SELECT VALUE id FROM knowledge_ingestion_receipts WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_ingestion_repair_queue WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_ingestion_repair_queue WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_code_files WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_code_files WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_code_scip_imports WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_code_repair_queue WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_code_repair_queue WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_ontology_terms WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_ontology_aliases WHERE term_id IN (SELECT VALUE id FROM knowledge_memory_ontology_terms WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_ontology_aliases WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_facts WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_facts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_facts WHERE subject_entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_facts WHERE object_entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_conflict_detection_findings WHERE job_id IN (SELECT VALUE id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace) AND (job_id IN (SELECT VALUE id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_conflict_detection_findings WHERE conflict_id IN (SELECT VALUE id FROM knowledge_claim_conflicts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) AND (job_id IN (SELECT VALUE id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_conflict_resolution_jobs WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_conflict_resolution_jobs WHERE conflict_id IN (SELECT VALUE id FROM knowledge_claim_conflicts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_bridge_decisions WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_bridge_decisions WHERE entity_id_a IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_memory_bridge_decisions WHERE entity_id_b IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_semantic_catalog_entries WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_document_embeds WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_document_backlinks WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_document_backlinks WHERE source_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_folders WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_folders WHERE parent_folder_id IN (SELECT VALUE id FROM loom_folders WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_folder_members WHERE folder_id IN (SELECT VALUE id FROM loom_folders WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_folder_members WHERE block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_folder_members WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_wiki_overlays WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_quick_switcher_recents WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_workbench_layout_states WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_workspace_settings_states WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_rich_document_drafts WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_rich_document_drafts WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_workspace_search_bookmark_states WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_debug_breakpoints WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_debug_breakpoints WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM media_asset_tiers WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM media_asset_tiers WHERE asset_id IN (SELECT VALUE id FROM assets WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_collections WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_collection_members WHERE collection_id IN (SELECT VALUE id FROM loom_collections WHERE workspace_id = $workspace) AND (collection_id IN (SELECT VALUE id FROM loom_collections WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_collection_members WHERE asset_id IN (SELECT VALUE id FROM assets WHERE workspace_id = $workspace) AND (collection_id IN (SELECT VALUE id FROM loom_collections WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_ai_suggestions WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_canvas_boards WHERE block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_canvas_boards WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_canvas_placements WHERE canvas_block_id IN (SELECT VALUE id FROM loom_canvas_boards WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_canvas_placements WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_canvas_visual_edges WHERE canvas_block_id IN (SELECT VALUE id FROM loom_canvas_boards WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_canvas_visual_edges WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_canvas_visual_edges WHERE from_placement_id IN (SELECT VALUE id FROM loom_canvas_placements WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_canvas_visual_edges WHERE to_placement_id IN (SELECT VALUE id FROM loom_canvas_placements WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_block_search_index WHERE block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_block_search_index WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM calendar_activity_spans WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM stage_capture_artifacts WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM fems_memory_packs WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM fems_memory_proposals WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM fems_memory_items WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM fems_memory_commit_reports WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM fems_memory_commit_reports WHERE proposal_id IN (SELECT VALUE id FROM fems_memory_proposals WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM fems_memory_commit_fr_outbox WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM fems_memory_commit_fr_outbox WHERE proposal_id IN (SELECT VALUE id FROM fems_memory_proposals WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM fems_memory_commit_fr_outbox WHERE commit_id IN (SELECT VALUE id FROM fems_memory_commit_reports WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM fems_memory_lifecycle_fr_outbox WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM fems_memory_lifecycle_fr_outbox WHERE proposal_id IN (SELECT VALUE id FROM fems_memory_proposals WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM loom_block_view_fr_outbox WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
FOR $source IN (SELECT id FROM knowledge_sources WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'knowledge_source' AND external_resource_id = record::id($source.id) AND lifecycle_state = 'active') != 1 { RETURN false; }; };
FOR $source IN (SELECT id FROM knowledge_code_files WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'knowledge_code_file' AND external_resource_id = record::id($source.id) AND lifecycle_state = 'active') != 1 { RETURN false; }; };
FOR $source IN (SELECT id FROM fems_memory_packs WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'memory_pack' AND external_resource_id = $external AND lifecycle_state = 'active') != 1 { RETURN false; }; };
FOR $source IN (SELECT id FROM fems_memory_proposals WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'memory_proposal' AND external_resource_id = $external AND lifecycle_state = 'active') != 1 { RETURN false; }; };
FOR $source IN (SELECT id FROM fems_memory_items WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'memory_item' AND external_resource_id = $external AND lifecycle_state = 'active') != 1 { RETURN false; }; };
FOR $source IN (SELECT id FROM fems_memory_commit_reports WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'memory_commit_report' AND external_resource_id = $external AND lifecycle_state = 'active') != 1 { RETURN false; }; };
    FOR $row IN (SELECT created_in_session_id FROM knowledge_source_roots WHERE workspace_id = $workspace) { IF $row.created_in_session_id = NONE OR $row.created_in_session_id.account_id != $account OR $row.created_in_session_id.access_space_id != $space { RETURN false; }; };
    FOR $row IN (SELECT created_in_session_id FROM knowledge_index_runs WHERE workspace_id = $workspace) { IF $row.created_in_session_id = NONE OR $row.created_in_session_id.account_id != $account OR $row.created_in_session_id.access_space_id != $space { RETURN false; }; };
    FOR $run IN (SELECT scope FROM knowledge_index_runs WHERE workspace_id = $workspace) {
        IF $run.scope.source_ids = NONE { RETURN false; };
        FOR $key IN $run.scope.source_ids {
            IF type::record('knowledge_sources', $key).workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', $key, 'delete', 'fs.write') { RETURN false; };
        };
    };
    FOR $entity IN (SELECT * FROM knowledge_entities WHERE workspace_id = $workspace) {
        IF $entity.entity_kind = 'loom_block' AND $entity.primary_source_id = NONE {
            IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind IN ['loom_block','rich_document'] AND external_resource_id = $entity.entity_key AND lifecycle_state = 'active') != 1 { RETURN false; };
        } ELSE IF $entity.primary_source_id = NONE OR $entity.primary_source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($entity.primary_source_id), 'delete', 'fs.write') { RETURN false; };
        FOR $link IN (SELECT span_id FROM knowledge_entity_spans WHERE entity_id = $entity.id) {
            IF $link.span_id.source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($link.span_id.source_id), 'delete', 'fs.write') { RETURN false; };
        };
    };
    FOR $edge IN (SELECT * FROM knowledge_edges WHERE workspace_id = $workspace) {
        IF $edge.source_entity_id.workspace_id != $workspace OR $edge.target_entity_id.workspace_id != $workspace { RETURN false; };
        FOR $link IN (SELECT span_id FROM knowledge_edge_spans WHERE edge_id = $edge.id) {
            IF $link.span_id.source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($link.span_id.source_id), 'delete', 'fs.write') { RETURN false; };
        };
    };
    IF array::len(SELECT id FROM knowledge_ingestion_receipts WHERE workspace_id = $workspace AND (source_id.workspace_id = $workspace) != true) > 0
        OR array::len(SELECT id FROM knowledge_ingestion_spans WHERE workspace_id = $workspace AND (source_id.workspace_id = $workspace AND receipt_id.workspace_id = $workspace AND receipt_id.source_id = source_id) != true) > 0
        OR array::len(SELECT id FROM knowledge_ingestion_repair_queue WHERE workspace_id = $workspace AND (source_id.workspace_id = $workspace) != true) > 0
        OR array::len(SELECT id FROM knowledge_code_repair_queue WHERE workspace_id = $workspace AND (source_id.workspace_id = $workspace) != true) > 0 { RETURN false; };
    RETURN true;
};
DEFINE FUNCTION OVERWRITE fn::mt120_document_delete($document: string, $workspace: string) {
    IF !fn::mt120_document_access($document, $workspace, 'delete', 'fs.write') { RETURN false; };
    LET $doc = type::record('knowledge_rich_documents', $document);
    LET $block = type::record('loom_blocks', $document);
    LET $ws = type::record('workspaces', $workspace);
    IF $doc.workspace_id != $ws { RETURN false; };
    IF array::len(SELECT id FROM knowledge_sources WHERE loom_block_id = $block) > 0
        OR array::len(SELECT id FROM loom_block_knowledge_bridge WHERE block_id = $block) > 0
        OR array::len(SELECT id FROM loom_folder_members WHERE block_id = $block) > 0
        OR array::len(SELECT id FROM loom_canvas_boards WHERE block_id = $block) > 0
        OR array::len(SELECT id FROM loom_canvas_placements WHERE placed_block_id = $block) > 0 { RETURN false; };
    IF array::len(SELECT id FROM loom_block_search_index WHERE block_id = $block AND (workspace_id = $ws) != true) > 0
        OR array::len(SELECT id FROM knowledge_rich_document_drafts WHERE rich_document_id = $doc AND (workspace_id = $ws) != true) > 0 { RETURN false; };
    FOR $edge IN (SELECT * FROM loom_edges WHERE source_block_id = $block OR target_block_id = $block) {
        IF $edge.workspace_id != $ws OR $edge.source_block_id.workspace_id != $ws OR $edge.target_block_id.workspace_id != $ws
            OR $edge.source_block_id.source_rich_document_id = NONE OR $edge.target_block_id.source_rich_document_id = NONE
            OR !fn::mt120_document_access(record::id($edge.source_block_id.source_rich_document_id), $workspace, 'update', 'fs.write')
            OR !fn::mt120_document_access(record::id($edge.target_block_id.source_rich_document_id), $workspace, 'update', 'fs.write') { RETURN false; };
    };
    FOR $backlink IN (SELECT * FROM knowledge_document_backlinks WHERE source_document_id = $doc OR target = $document OR target = $doc.title) {
        IF $backlink.workspace_id != $ws OR $backlink.source_document_id.workspace_id != $ws
            OR !fn::mt120_document_access(record::id($backlink.source_document_id), $workspace, 'update', 'fs.write') { RETURN false; };
    };
    FOR $source IN (SELECT * FROM knowledge_sources WHERE workspace_id = $ws AND source_kind = 'rich_document' AND provenance.rich_document_id = $document) {
        IF !fn::mt109_has_grant('knowledge_source', record::id($source.id), 'update', 'fs.write') { RETURN false; };
    };
    RETURN true;
};
DEFINE FUNCTION OVERWRITE fn::mt120_index_source_read($source: option<record<knowledge_sources>>, $workspace: record<workspaces>) {
    RETURN $source != NONE AND $source.workspace_id = $workspace AND $source.source_kind = 'file'
        AND fn::mt109_source_read('knowledge_source', record::id($source), record::id($workspace), 'workspace', record::id($workspace));
};
DEFINE FUNCTION OVERWRITE fn::mt120_entity_read($entity: record<knowledge_entities>) {
    IF !record::exists($entity) OR !fn::mt120_index_source_read($entity.primary_source_id, $entity.workspace_id) { RETURN false; };
    LET $evidence_rows = (SELECT span_id FROM knowledge_entity_spans WHERE entity_id = $entity);
    FOR $evidence IN $evidence_rows {
        IF !fn::mt120_index_source_read($evidence.span_id.source_id, $entity.workspace_id) { RETURN false; };
    };
    RETURN true;
};
DEFINE FUNCTION OVERWRITE fn::mt120_edge_read($edge: record<knowledge_edges>) {
    IF !record::exists($edge) OR $edge.source_entity_id.workspace_id != $edge.workspace_id
        OR $edge.target_entity_id.workspace_id != $edge.workspace_id
        OR !fn::mt120_entity_read($edge.source_entity_id) OR !fn::mt120_entity_read($edge.target_entity_id) { RETURN false; };
    LET $evidence_rows = (SELECT span_id FROM knowledge_edge_spans WHERE edge_id = $edge);
    FOR $evidence IN $evidence_rows {
        IF !fn::mt120_index_source_read($evidence.span_id.source_id, $edge.workspace_id) { RETURN false; };
    };
    RETURN true;
};
DEFINE FUNCTION OVERWRITE fn::mt120_nav_receipt($resource: option<record<protected_resources>>, $session: option<record<authenticated_sessions>>, $capability: option<string>, $action: option<string>, $wsids: array<string>, $event: string, $source: string, $aggregate: string, $query_kind: string, $payload: object, $actor_kind: string, $actor_id: string, $session_run: string, $write: bool) {
    IF !fn::mt109_live_session() OR $resource = NONE OR $session = NONE OR array::len($wsids) != 1
        OR $resource.resource_kind != 'workspace' OR $resource.external_resource_id != $wsids[0]
        OR $resource.owner_account_id != $auth.account_id OR $resource.access_space_id != $auth.access_space_id
        OR $event != 'KNOWLEDGE_RETRIEVAL_TRACE_RECORDED' OR $source != 'knowledge_code_nav' OR $aggregate != 'knowledge_code_nav'
        OR $query_kind NOT IN ['symbol_lookup','symbol_get','symbol_references','symbol_tests','symbol_spans','file_lens']
        OR $capability != 'memory.read' OR $action != 'read' OR $payload.kind != 'code_nav_query'
        OR $payload.query_kind != $query_kind OR $payload.workspace_id != $wsids[0]
        OR $payload.minted_by_principal != record::id($session.principal_id)
        OR $payload.account_id != record::id($session.account_id) OR $payload.access_space_id != record::id($session.access_space_id)
        OR $payload.delegation_chain != $session.delegation_chain OR $session.account_id != $auth.account_id
        OR $session.access_space_id != $auth.access_space_id OR $session_run != record::id($session)
        OR $actor_kind != $session.principal_id.actor_kind OR $actor_id != $session.principal_id.actor_id
        OR !fn::mt109_has_workspace_access($wsids[0], 'read', 'memory.read') { RETURN false; };
    IF $write AND ($session != $auth.id OR !fn::mt109_ledger_access($resource, $session, $capability, $action)) { RETURN false; };
    LET $witness = $payload.read_witnesses;
    IF $witness = NONE OR $witness.entity_ids = NONE OR $witness.edge_ids = NONE OR $witness.source_ids = NONE OR $witness.span_ids = NONE { RETURN false; };
    LET $workspace = type::record('workspaces', $wsids[0]);
    FOR $key IN $witness.entity_ids {
        LET $entity = type::record('knowledge_entities', $key);
        IF $entity.workspace_id != $workspace OR !fn::mt120_entity_read($entity) { RETURN false; };
    };
    FOR $key IN $witness.edge_ids {
        LET $edge = type::record('knowledge_edges', $key);
        IF $edge.workspace_id != $workspace OR !fn::mt120_edge_read($edge) { RETURN false; };
    };
    FOR $key IN $witness.source_ids {
        IF !fn::mt120_index_source_read(type::record('knowledge_sources', $key), $workspace) { RETURN false; };
    };
    FOR $key IN $witness.span_ids {
        LET $span = type::record('knowledge_spans', $key);
        IF !record::exists($span) OR !fn::mt120_index_source_read($span.source_id, $workspace) { RETURN false; };
    };
    IF $query_kind IN ['symbol_get','symbol_references','symbol_tests','symbol_spans']
        AND !($witness.entity_ids CONTAINS $payload.query.entity_id) { RETURN false; };
    IF $query_kind = 'symbol_lookup' AND $payload.query.matches > 0 AND array::len($witness.entity_ids) = 0 { RETURN false; };
    IF $query_kind = 'file_lens' AND $payload.query.entries > 0 AND (array::len($witness.entity_ids) = 0 OR array::len($witness.source_ids) = 0) { RETURN false; };
    IF $query_kind = 'symbol_spans' AND $payload.query.spans > 0 AND array::len($witness.span_ids) = 0 { RETURN false; };
    IF (($query_kind = 'symbol_tests' AND $payload.query.tests > 0) OR ($query_kind = 'symbol_references' AND ($payload.query.callers > 0 OR $payload.query.callees > 0))) AND array::len($witness.edge_ids) = 0 { RETURN false; };
    RETURN true;
};
DEFINE FUNCTION OVERWRITE fn::mt120_nav_quiet_receipt($resource: option<record<protected_resources>>, $session: option<record<authenticated_sessions>>, $capability: option<string>, $action: option<string>, $wsids: array<string>, $event: string, $source: string, $aggregate: string, $receipt: string, $payload: object, $actor_kind: string, $actor_id: string, $session_run: string, $write: bool) {
    IF !fn::mt109_live_session() OR $event != 'KNOWLEDGE_QUIET_BACKGROUND_WORK_RECORDED'
        OR $source != 'parallel_swarm_state_recovery' OR $aggregate != 'parallel_swarm_quiet_background_work'
        OR $payload.schema_id != 'hsk.parallel_swarm.quiet_background_work@1' OR $payload.work_kind != 'backend_navigation'
        OR $payload.receipt_id != $receipt OR $payload.evidence_ref != 'event://' + $payload.subject_id
        OR $session = NONE OR $resource = NONE OR $capability != 'memory.read' OR $action != 'read'
        OR array::len($wsids) != 1 OR $payload.workspace_id != $wsids[0]
        OR $resource.resource_kind != 'workspace' OR $resource.external_resource_id != $wsids[0]
        OR $resource.owner_account_id != $auth.account_id OR $resource.access_space_id != $auth.access_space_id
        OR $payload.minted_by_principal != record::id($session.principal_id)
        OR $payload.account_id != record::id($session.account_id) OR $payload.access_space_id != record::id($session.access_space_id)
        OR $payload.delegation_chain != $session.delegation_chain OR $session.account_id != $auth.account_id
        OR $session.access_space_id != $auth.access_space_id OR $session_run != record::id($session)
        OR $actor_kind != $session.principal_id.actor_kind OR $actor_id != $session.principal_id.actor_id { RETURN false; };
    IF $write AND ($session != $auth.id OR !fn::mt109_ledger_access($resource, $session, $capability, $action)) { RETURN false; };
    LET $nav = type::record('kernel_event_ledger', $payload.subject_id);
    RETURN record::exists($nav) AND $nav.wsids = $wsids AND $nav.authority_session_id = $session
        AND fn::mt120_nav_receipt($nav.authority_resource_id, $nav.authority_session_id, $nav.authority_capability_id, $nav.authority_action, $nav.wsids, $nav.event_type, $nav.source_component, $nav.aggregate_type, $nav.aggregate_id, $nav.payload, $nav.actor_kind, $nav.actor_id, $nav.session_run_id, false);
};
DEFINE FUNCTION OVERWRITE fn::mt120_nav_quiet_row($row: object, $write: bool) {
    LET $event = $row.event_ledger_event_id;
    RETURN $row.work_kind = 'backend_navigation' AND record::exists($event)
        AND $row.receipt_id = $event.aggregate_id AND $row.workspace_id = $event.payload.workspace_id
        AND $row.subject_id = $event.payload.subject_id AND $row.evidence_ref = $event.payload.evidence_ref
        AND $row.session_id = $event.session_run_id AND $row.actor_id = $event.actor_id
        AND $row.quiet_policy_jsonb = $event.payload.quiet_policy
        AND $row.wp_id = $event.payload.wp_id AND $row.mt_id = $event.payload.mt_id
        AND fn::mt120_nav_quiet_receipt($event.authority_resource_id, $event.authority_session_id, $event.authority_capability_id, $event.authority_action, $event.wsids, $event.event_type, $event.source_component, $event.aggregate_type, $event.aggregate_id, $event.payload, $event.actor_kind, $event.actor_id, $event.session_run_id, $write);
};
DEFINE FIELD OVERWRITE created_in_session_id ON TABLE knowledge_source_roots TYPE option<record<authenticated_sessions>> PERMISSIONS FOR select, create FULL FOR update NONE;
DEFINE FIELD OVERWRITE created_in_session_id ON TABLE knowledge_index_runs TYPE option<record<authenticated_sessions>> PERMISSIONS FOR select, create FULL FOR update NONE;
DEFINE FUNCTION OVERWRITE fn::mt120_index_source_write($source: option<record<knowledge_sources>>, $workspace: record<workspaces>) {
    RETURN $source != NONE AND $source.workspace_id = $workspace AND $source.source_kind = 'file'
        AND fn::mt109_has_grant('knowledge_source', record::id($source), 'update', 'memory.propose')
        AND fn::mt109_has_workspace_access(record::id($workspace), 'read', 'memory.read');
};
DEFINE FUNCTION OVERWRITE fn::mt120_entity_write($entity: record<knowledge_entities>, $source: option<record<knowledge_sources>>, $workspace: record<workspaces>) {
    IF !fn::mt120_index_source_write($source, $workspace) { RETURN false; };
    FOR $evidence IN (SELECT span_id FROM knowledge_entity_spans WHERE entity_id = $entity) {
        IF !fn::mt120_index_source_write($evidence.span_id.source_id, $workspace) { RETURN false; };
    };
    RETURN true;
};
DEFINE FUNCTION OVERWRITE fn::mt120_edge_write($edge: record<knowledge_edges>, $source: record<knowledge_entities>, $target: record<knowledge_entities>, $workspace: record<workspaces>) {
    IF $source.workspace_id != $workspace OR $target.workspace_id != $workspace
        OR !fn::mt120_entity_write($source, $source.primary_source_id, $workspace)
        OR !fn::mt120_entity_write($target, $target.primary_source_id, $workspace) { RETURN false; };
    FOR $evidence IN (SELECT span_id FROM knowledge_edge_spans WHERE edge_id = $edge) {
        IF !fn::mt120_index_source_write($evidence.span_id.source_id, $workspace) { RETURN false; };
    };
    RETURN true;
};
DEFINE FUNCTION OVERWRITE fn::mt120_index_run_access($row: object, $write: bool) {
    IF $row.created_in_session_id = NONE OR $row.created_in_session_id.account_id != $auth.account_id
        OR $row.created_in_session_id.access_space_id != $auth.access_space_id OR $row.scope.source_ids = NONE
        OR !fn::mt109_has_workspace_access(record::id($row.workspace_id), 'read', 'memory.read') { RETURN false; };
    IF $write AND !fn::mt109_has_workspace_access(record::id($row.workspace_id), 'update', 'memory.propose') { RETURN false; };
    FOR $key IN $row.scope.source_ids {
        LET $source = type::record('knowledge_sources', $key);
        IF !fn::mt120_index_source_read($source, $row.workspace_id) OR ($write AND !fn::mt120_index_source_write($source, $row.workspace_id)) { RETURN false; };
    };
    IF ($row.sources_seen > 0 OR $row.sources_indexed > 0 OR $row.spans_extracted > 0 OR $row.entities_detected > 0 OR $row.edges_written > 0) AND array::len($row.scope.source_ids) = 0 { RETURN false; };
    RETURN true;
};
DEFINE FUNCTION OVERWRITE fn::mt120_index_receipt($resource: option<record<protected_resources>>, $session: option<record<authenticated_sessions>>, $capability: option<string>, $action: option<string>, $wsids: array<string>, $event: string, $source: string, $aggregate: string, $aggregate_id: string, $payload: object, $actor_kind: string, $actor_id: string, $session_run: string, $write: bool) {
    IF !fn::mt109_live_session() OR $resource = NONE OR $session = NONE OR array::len($wsids) != 1
        OR $resource.resource_kind != 'workspace' OR $resource.external_resource_id != $wsids[0]
        OR $resource.owner_account_id != $auth.account_id OR $resource.access_space_id != $auth.access_space_id
        OR $capability != 'memory.propose' OR $action != 'create' OR $payload.workspace_id != $wsids[0]
        OR $payload.minted_by_principal != record::id($session.principal_id)
        OR $payload.account_id != record::id($session.account_id) OR $payload.access_space_id != record::id($session.access_space_id)
        OR $payload.delegation_chain != $session.delegation_chain OR $session.account_id != $auth.account_id
        OR $session.access_space_id != $auth.access_space_id OR $session_run != record::id($session)
        OR $actor_kind != $session.principal_id.actor_kind OR $actor_id != $session.principal_id.actor_id
        OR !fn::mt109_has_workspace_access($wsids[0], 'read', 'memory.read') { RETURN false; };
    IF $write AND ($session != $auth.id OR !fn::mt109_ledger_access($resource, $session, $capability, $action)) { RETURN false; };
    LET $workspace = type::record('workspaces', $wsids[0]);
    LET $kind = $payload.kind;
    IF $source = 'knowledge_ingestion' AND $event = 'VALIDATION_RECORDED' {
        IF $aggregate = 'knowledge_root_registration' AND $kind = 'root_registration_policy_decision' {
            RETURN fn::mt109_has_workspace_access($wsids[0], 'create', 'memory.propose');
        };
        IF $aggregate = 'knowledge_ingestion_batch' AND $kind = 'extraction_receipt_batch' AND $payload.run_token = $aggregate_id AND $payload.receipts != NONE {
            FOR $row IN $payload.receipts {
                LET $src = type::record('knowledge_sources', $row.source_id);
                IF $row.workspace_id != $wsids[0] OR !fn::mt120_index_source_read($src, $workspace)
                    OR ($write AND !fn::mt120_index_source_write($src, $workspace)) { RETURN false; };
            };
            RETURN true;
        };
        IF (($aggregate = 'knowledge_ingestion_receipt' AND $kind = 'extraction_receipt') OR ($aggregate = 'knowledge_source_lifecycle' AND $kind = 'source_stale_marked')) AND $payload.source_id = $aggregate_id {
            LET $src = type::record('knowledge_sources', $payload.source_id);
            RETURN fn::mt120_index_source_read($src, $workspace) AND (!$write OR fn::mt120_index_source_write($src, $workspace));
        };
        IF $aggregate != 'knowledge_ingestion_run' OR $kind NOT IN ['ingestion_run_started','ingestion_run_finished','ingestion_run_failed'] OR $payload.run_token != $aggregate_id { RETURN false; };
    } ELSE IF $source = 'knowledge_code_index' {
        IF $event = 'KNOWLEDGE_VALIDATION_RECORDED' AND $aggregate = 'knowledge_code_index_run' AND $kind = 'code_files_indexed_batch' AND $payload.index_run_id = $aggregate_id AND $payload.files != NONE {
            FOR $row IN $payload.files {
                LET $src = type::record('knowledge_sources', $row.source_id);
                IF $row.workspace_id != $wsids[0] OR !fn::mt120_index_source_read($src, $workspace)
                    OR ($write AND !fn::mt120_index_source_write($src, $workspace)) { RETURN false; };
            };
            RETURN array::len($payload.files) = $payload.file_count;
        };
        IF $event = 'KNOWLEDGE_VALIDATION_RECORDED' AND (($aggregate = 'knowledge_code_index_file' AND $kind IN ['code_file_indexed','code_file_parse_failed']) OR ($aggregate = 'knowledge_code_index_config' AND $kind = 'config_file_indexed')) AND $payload.source_id = $aggregate_id {
            LET $src = type::record('knowledge_sources', $payload.source_id);
            RETURN fn::mt120_index_source_read($src, $workspace) AND (!$write OR fn::mt120_index_source_write($src, $workspace));
        };
        IF $aggregate != 'knowledge_code_index_run' OR !(($event = 'KNOWLEDGE_INDEX_RUN_STARTED' AND $kind = 'code_index_run_started' AND $aggregate_id = $wsids[0]) OR ($event = 'KNOWLEDGE_INDEX_RUN_COMPLETED' AND $kind = 'code_index_run_completed' AND $aggregate_id = $payload.index_run_id) OR ($event = 'KNOWLEDGE_INDEX_RUN_FAILED' AND $kind = 'code_index_run_failed' AND $aggregate_id = $payload.index_run_id) OR ($event = 'KNOWLEDGE_INDEX_RUN_CANCELLED' AND $kind = 'code_index_run_cancelled' AND $aggregate_id = $payload.index_run_id)) { RETURN false; };
    } ELSE { RETURN false; };
    IF $payload.source_ids = NONE { RETURN false; };
    FOR $key IN $payload.source_ids {
        LET $src = type::record('knowledge_sources', $key);
        IF !fn::mt120_index_source_read($src, $workspace) OR ($write AND !fn::mt120_index_source_write($src, $workspace)) { RETURN false; };
    };
    IF $payload.files_ingested > 0 AND array::len($payload.source_ids) = 0 { RETURN false; };
    RETURN true;
};
-- RECORD_USER_PRODUCER_END
"#;
fn authority_nonce_stage_correction_statements() -> String {
    let mut statements = String::new();
    for (table, _) in AUTHORITY_NONCE_IMMUTABLE_FIELDS {
        let declaration = format!("DEFINE TABLE OVERWRITE {table} ");
        let start = SCHEMA.find(&declaration).expect("authority table must exist");
        let end = surql_statement_end(SCHEMA, start).expect("authority table must terminate");
        statements.push_str(&SCHEMA[start..end]);
        statements.push('\n');
    }
    for event in [
        "mt109_local_account_authorization_touch",
        "mt109_principal_authorization_touch",
        "mt109_access_space_authorization_touch",
        "mt109_authenticated_session_authorization_touch",
        "mt109_protected_resource_authorization_touch",
        "mt109_resource_grant_authorization_touch",
    ] {
        let declaration = format!("DEFINE EVENT OVERWRITE {event} ");
        let start = SCHEMA.find(&declaration).expect("authority nonce event must exist");
        let end = surql_statement_end(SCHEMA, start).expect("authority nonce event must terminate");
        statements.push_str(&SCHEMA[start..end]);
        statements.push('\n');
    }
    statements
}

fn schema_table_definition_bounds(source: &str, table: &str) -> (usize, usize) {
    let declaration = format!("DEFINE TABLE OVERWRITE {table} ");
    let start = source
        .find(&declaration)
        .expect("stage-correct table declaration must exist");
    let end = source[start..]
        .find(";\n")
        .map(|offset| start + offset + 1)
        .expect("stage-correct table declaration must terminate");
    (start, end)
}

fn schema_event_definition_bounds(source: &str, event: &str) -> (usize, usize) {
    let declaration = format!("DEFINE EVENT OVERWRITE {event} ");
    let start = source
        .find(&declaration)
        .expect("Loom source-integrity event declaration must exist");
    let end = source[start..]
        .find("\n-- MT109_AUTHORITY_END")
        .map(|offset| start + offset)
        .expect("Loom source-integrity event declaration must terminate");
    (start, end)
}

fn schema_field_definition_bounds(source: &str, table: &str, field: &str) -> (usize, usize) {
    let declaration = format!("DEFINE FIELD OVERWRITE {field} ON TABLE {table} ");
    let start = source
        .find(&declaration)
        .expect("stage-correct field declaration must exist");
    let end = source[start..]
        .find(";\n")
        .map(|offset| start + offset + 1)
        .expect("stage-correct field declaration must terminate");
    (start, end)
}

fn schema_event_definition_bounds_until_next_table(source: &str, event: &str) -> (usize, usize) {
    let declaration = format!("DEFINE EVENT OVERWRITE {event} ");
    let start = source
        .find(&declaration)
        .expect("stage-correct event declaration must exist");
    let end = source[start..]
        .find("\nDEFINE TABLE OVERWRITE ")
        .map(|offset| start + offset)
        .expect("stage-correct event declaration must precede a table");
    (start, end)
}

fn mt120_record_user_update_guard_event_statements() -> &'static str {
    record_user_update_guard_event_block(SCHEMA)
}

fn record_user_update_guard_event_block(source: &str) -> &str {
    const BEGIN: &str = "-- MT120_RECORD_USER_UPDATE_GUARD_EVENT_BEGIN";
    const END: &str = "-- MT120_RECORD_USER_UPDATE_GUARD_EVENT_END";
    let start = source
        .find(BEGIN)
        .expect("record-user update event block must exist");
    let end = source[start..]
        .find(END)
        .map(|offset| start + offset + END.len())
        .expect("record-user update event block must terminate");
    &source[start..end]
}

fn mt120_record_user_update_stage_correction_statements() -> String {
    let mut statements = String::new();
    for table in MT120_RECORD_USER_UPDATE_GUARD_TABLES {
        let (start, end) = schema_table_definition_bounds(SCHEMA, table);
        statements.push_str(&SCHEMA[start..end]);
        statements.push('\n');
    }
    statements.push_str(mt120_record_user_update_guard_event_statements());
    statements.push('\n');
    statements
}

fn mt120_document_upgrade_statements() -> String {
    let mut statements = String::from(MT120_DOCUMENT_ACCESS_BLOCK);
    statements.push_str(MT120_IDEMPOTENCY_BLOCK);
    statements.push_str(RECORD_USER_PRODUCER_BLOCK);
    for (_, current) in MT120_DOCUMENT_TABLE_UPGRADES {
        statements.push_str(current);
        statements.push('\n');
    }
    statements.push_str(&authority_nonce_stage_correction_statements());
    statements.push('\n');
    statements.push_str(&mt120_record_user_update_stage_correction_statements());
    statements.push_str(&mt120_loom_bundle_table_statements());
    // Last, so the revision-160 deltas win over the stage-correction constants above.
    statements.push_str(&schema_delta_upgrade_statements());
    statements
}

const MT120_LOOM_BUNDLE_TABLES: [&str; 10] = [
    "protected_resources",
    "resource_grants",
    "loom_blocks",
    "kernel_event_ledger",
    "knowledge_entities",
    "loom_block_knowledge_bridge",
    "loom_canvas_boards",
    "loom_canvas_placements",
    "loom_canvas_visual_edges",
    "loom_block_search_index",
];

const MT120_LOOM_CREATED_SESSION_FIELD: &str =
    "DEFINE FIELD OVERWRITE created_in_session_id ON TABLE loom_blocks TYPE option<record<authenticated_sessions>> REFERENCE ON DELETE REJECT;\n";
const MT120_LOOM_CANVAS_PLACEMENT_RELATION_FIELDS: [&str; 3] =
    ["canvas_block_id", "workspace_id", "placed_block_id"];

fn mt120_loom_bundle_table_statements() -> String {
    let mut statements = String::new();
    for table in MT120_LOOM_BUNDLE_TABLES {
        let (start, end) = schema_table_definition_bounds(SCHEMA, table);
        statements.push_str(&SCHEMA[start..end]);
        statements.push('\n');
    }
    for field in MT120_LOOM_CANVAS_PLACEMENT_RELATION_FIELDS {
        let (start, end) = schema_field_definition_bounds(SCHEMA, "loom_canvas_placements", field);
        statements.push_str(&SCHEMA[start..end]);
        statements.push('\n');
    }
    statements.push_str(MT120_LOOM_CREATED_SESSION_FIELD);
    let (start, end) = schema_event_definition_bounds(SCHEMA, "mt109_loom_source_integrity");
    statements.push_str(&SCHEMA[start..end]);
    statements.push('\n');
    let (start, end) = schema_event_definition_bounds_until_next_table(
        SCHEMA,
        "enforce_loom_canvas_placement_integrity",
    );
    statements.push_str(&SCHEMA[start..end]);
    statements.push('\n');
    // MT-109 C2: Atelier projection delete, backlink link kinds and rich-document sources.
    for table in [
        "atelier_intake_item_loom_projection",
        "knowledge_document_backlinks",
        "knowledge_sources",
        // MT-109 C3: account-scoped Loom routes (folders, wiki, tags/edges, assets, collections,
        // AI suggestions, saved views, quick switcher) get least-privilege record-user permissions.
        "loom_edges",
        "loom_block_view_fr_outbox",
        "assets",
        "media_asset_tiers",
        "loom_folders",
        "loom_folder_members",
        "storage_graph_anchors",
        "knowledge_wiki_projections",
        "loom_wiki_overlays",
        "knowledge_quick_switcher_recents",
        "loom_collections",
        "loom_collection_members",
        "loom_ai_suggestions",
    ] {
        let (start, end) = schema_table_definition_bounds(SCHEMA, table);
        statements.push_str(&SCHEMA[start..end]);
        statements.push('\n');
    }
    statements
}

/// MT-109 C2 schema deltas (workspace-delete Loom entities, loom_block update receipt, Canvas
/// visual-edge delete, Atelier projection delete, standalone search-index update). Predecessor
/// reconstructions revert them; upgrades re-emit them from [`SCHEMA`] via
/// [`schema_delta_upgrade_statements`].
const MT109_C2_SCHEMA_DELTAS: [(&str, &str); 11] = [
    ("        IF $entity.entity_kind = 'loom_block' AND $entity.primary_source_id = NONE {\n            IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind IN ['loom_block','rich_document'] AND external_resource_id = $entity.entity_key AND lifecycle_state = 'active') != 1 { RETURN false; };\n        } ELSE IF $entity.primary_source_id = NONE OR $entity.primary_source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($entity.primary_source_id), 'delete', 'fs.write') { RETURN false; };\n", "        IF $entity.primary_source_id = NONE OR $entity.primary_source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($entity.primary_source_id), 'delete', 'fs.write') { RETURN false; };\n"),
    ("    IF $resource.resource_kind = 'loom_block' AND $resource.external_resource_id = $payload.block_id\n        AND $capability = 'fs.write' AND $action = 'update'\n        AND $event = 'KNOWLEDGE_LOOM_BLOCK_MUTATED' AND $source = 'loom_block' AND $aggregate = 'loom_block'\n        AND $aggregate_id = $payload.block_id AND $payload.type = 'knowledge_loom_block_mutated' AND $payload.operation = 'update'\n        AND type::record('loom_blocks', $payload.block_id).workspace_id = type::record('workspaces', $wsids[0]) {\n        RETURN ($write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)\n                AND fn::mt120_loom_block_access($payload.block_id, $wsids[0], 'update', 'fs.write'))\n            OR (!$write AND fn::mt120_loom_block_access($payload.block_id, $wsids[0], 'read', 'fs.read'));\n    };\n", ""),
    ("                FOR create, update NONE\n                FOR delete WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));\nDEFINE FIELD OVERWRITE visual_edge_id", "                FOR create, update NONE\n                FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id));\nDEFINE FIELD OVERWRITE visual_edge_id"),
    ("DEFINE TABLE OVERWRITE atelier_intake_item_loom_projection SCHEMAFULL PERMISSIONS FOR select, create, update NONE FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write');\n", "DEFINE TABLE OVERWRITE atelier_intake_item_loom_projection SCHEMAFULL PERMISSIONS FOR select, create, update NONE FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id));\n"),
    ("                FOR update WHERE (block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')) OR (block_id.source_rich_document_id = NONE AND block_id.workspace_id = workspace_id AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'update', 'fs.write'))\n                FOR delete WHERE block_id.source_rich_document_id != NONE", "                FOR update WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')\n                FOR delete WHERE block_id.source_rich_document_id != NONE"),
    ("    RETURN $row.resource_kind IN ['flight_recorder', 'memory_pack', 'memory_proposal', 'memory_commit_report', 'memory_item', 'memory_item_count']\n        AND $row.parent_resource_id.resource_kind = 'workspace'", "    RETURN $row.resource_kind = 'flight_recorder'\n        AND $row.parent_resource_id.resource_kind = 'workspace'"),
    ("             AND ['fs.read','fs.write','fr.read','fr.ingest.runtime_chat','fr.ingest.native_editor','memory.read','memory.propose','memory.review','memory.commit'] CONTAINSALL $row.capability_ids)\n          OR ($row.resource_id.resource_kind IN ['memory_pack','memory_proposal','memory_commit_report','memory_item','memory_item_count'] AND ['create','read','update','delete'] CONTAINSALL $row.actions AND ['memory.read','memory.propose','memory.review','memory.commit','fs.write'] CONTAINSALL $row.capability_ids AND $row.actions CONTAINS 'delete' AND $row.capability_ids CONTAINS 'fs.write')\n", "             AND ['fs.read','fs.write','fr.read','fr.ingest.runtime_chat','fr.ingest.native_editor','memory.read','memory.propose'] CONTAINSALL $row.capability_ids)\n"),
    ("        RETURN $source.created_in_session_id = $auth.id AND $source.source_kind IN ['file', 'rich_document']\n", "        RETURN $source.created_in_session_id = $auth.id AND $source.source_kind = 'file'\n"),
    ("    PERMISSIONS FOR select WHERE source_kind IN ['file', 'rich_document'] AND fn::mt109_source_read('knowledge_source', source_id, record::id(workspace_id), 'workspace', record::id(workspace_id))\n                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND source_kind IN ['file', 'rich_document'] AND (root_id", "    PERMISSIONS FOR select WHERE source_kind = 'file' AND fn::mt109_source_read('knowledge_source', source_id, record::id(workspace_id), 'workspace', record::id(workspace_id))\n                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND source_kind = 'file' AND (root_id"),
    ("DEFINE TABLE OVERWRITE knowledge_document_backlinks SCHEMAFULL\n    PERMISSIONS FOR select WHERE source_document_id.workspace_id = workspace_id AND fn::mt120_document_access(record::id(source_document_id), record::id(workspace_id), 'read', 'fs.read') AND (fn::mt120_document_access(target, record::id(workspace_id), 'read', 'fs.read') OR !record::exists(type::record('knowledge_rich_documents', target)) OR (source_document_id.created_in_session_id = $auth.id AND fn::mt120_document_access(target, record::id(workspace_id), 'update', 'fs.write')))\n                FOR create WHERE source_document_id.workspace_id = workspace_id AND fn::mt120_document_access(record::id(source_document_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_document_access(target, record::id(workspace_id), 'read', 'fs.read') OR fn::mt120_document_access(target, record::id(workspace_id), 'update', 'fs.write') OR !record::exists(type::record('knowledge_rich_documents', target)))\n                FOR update WHERE source_document_id.workspace_id = workspace_id AND fn::mt120_document_access(record::id(source_document_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_document_access(target, record::id(workspace_id), 'read', 'fs.read') OR !record::exists(type::record('knowledge_rich_documents', target)))\n                FOR delete WHERE source_document_id.workspace_id = workspace_id AND fn::mt120_document_access(record::id(source_document_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_document_access(target, record::id(workspace_id), 'read', 'fs.read') OR !record::exists(type::record('knowledge_rich_documents', target)));\n", "DEFINE TABLE OVERWRITE knowledge_document_backlinks SCHEMAFULL\n    PERMISSIONS FOR select WHERE source_document_id.workspace_id = workspace_id AND link_kind = 'wikilink' AND fn::mt120_document_access(record::id(source_document_id), record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_document_access(target, record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE source_document_id.workspace_id = workspace_id AND link_kind = 'wikilink' AND fn::mt120_document_access(record::id(source_document_id), record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(target, record::id(workspace_id), 'read', 'fs.read')\n                FOR update WHERE source_document_id.workspace_id = workspace_id AND link_kind = 'wikilink' AND fn::mt120_document_access(record::id(source_document_id), record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(target, record::id(workspace_id), 'read', 'fs.read')\n                FOR delete WHERE source_document_id.workspace_id = workspace_id AND link_kind = 'wikilink' AND fn::mt120_document_access(record::id(source_document_id), record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(target, record::id(workspace_id), 'read', 'fs.read');\n"),
    ("    RETURN ($write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)\n            AND fn::mt120_loom_block_access($payload.canvas_block_id, $wsids[0], 'update', 'fs.write')\n            AND (fn::mt120_loom_block_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read') OR fn::mt120_document_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read')))\n        OR (!$write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)\n            AND fn::mt120_loom_block_access($payload.canvas_block_id, $wsids[0], 'update', 'fs.write')\n            AND (fn::mt120_loom_block_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read') OR fn::mt120_document_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read')))\n        OR (!$write AND fn::mt120_loom_block_access($payload.canvas_block_id, $wsids[0], 'read', 'fs.read')\n            AND (fn::mt120_loom_block_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read') OR fn::mt120_document_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read')));\n", "    RETURN ($write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)\n            AND fn::mt120_loom_block_access($payload.canvas_block_id, $wsids[0], 'update', 'fs.write')\n            AND fn::mt120_loom_block_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read'))\n        OR (!$write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)\n            AND fn::mt120_loom_block_access($payload.canvas_block_id, $wsids[0], 'update', 'fs.write')\n            AND fn::mt120_loom_block_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read'))\n        OR (!$write AND fn::mt120_loom_block_access($payload.canvas_block_id, $wsids[0], 'read', 'fs.read')\n            AND fn::mt120_loom_block_access($payload.placed_block_id, $wsids[0], 'read', 'fs.read'));\n"),
];

// Revision 174. Reconstruct the prior predicates before applying the older Loom deltas.
const MT153_DELETE_DELTAS: [(&str, &str, &str); 3] = [
    (
        "loom_folder_members",
        r#"FOR delete WHERE (folder_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write'))"#,
        r#"FOR delete WHERE (folder_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write'))"#,
    ),
    (
        "loom_canvas_visual_edges",
        r#"FOR delete WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'delete', 'fs.write')"#,
        r#"FOR delete WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write')"#,
    ),
    (
        "loom_edges",
        r#"AND fn::mt120_loom_endpoint_access(target_block_id, record::id(workspace_id), 'read', 'fs.read')
                    AND $wp012_original_session = record::id($auth.id) AND $wp012_original_capability = 'fs.write'
                    AND type::is_string($wp012_original_resource)
                    AND type::record('protected_resources', $wp012_original_resource).external_resource_id = $wp012_original_workspace
                    AND ((type::record('protected_resources', $wp012_original_resource).resource_kind = 'workspace'
                            AND $wp012_original_workspace = record::id(workspace_id)
                            AND (($wp012_original_action = 'delete' AND fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write'))
                                OR ($wp012_original_action = 'update' AND edge_type = 'tag' AND string::starts_with(edge_id, 'KTAG-')
                                    AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write'))))
                        OR ($wp012_original_action = 'update' AND edge_type = 'tag' AND $wp012_original_workspace = record::id(source_block_id)
                            AND ((source_block_id.source_rich_document_id = NONE AND type::record('protected_resources', $wp012_original_resource).resource_kind = 'loom_block')
                                OR (source_block_id.source_rich_document_id != NONE AND type::record('protected_resources', $wp012_original_resource).resource_kind = 'rich_document')))))
                    OR fn::mt120_workspace_delete(record::id(workspace_id));"#,
        r#"AND fn::mt120_loom_endpoint_access(target_block_id, record::id(workspace_id), 'read', 'fs.read')) OR fn::mt120_workspace_delete(record::id(workspace_id));"#,
    ),
];

/// MT-109 C3 schema deltas (Loom endpoint helper, workspace/block Loom receipts, record-user
/// permissions for the account-scoped Loom routes). Predecessor reconstructions revert them before
/// the C2 deltas; upgrades re-emit them from [`SCHEMA`] via [`schema_delta_upgrade_statements`].
const MT109_C3_SCHEMA_DELTAS: [(&str, &str); 22] = [
    ("DEFINE FUNCTION OVERWRITE fn::mt120_loom_endpoint_access($block: option<record<loom_blocks>>, $workspace: string, $action: string, $capability: string) {\n    IF $block = NONE OR $block.workspace_id != type::record('workspaces', $workspace) { RETURN false; };\n    IF $block.source_rich_document_id = NONE {\n        RETURN fn::mt120_loom_block_access(record::id($block), $workspace, $action, $capability);\n    };\n    RETURN record::id($block.source_rich_document_id) = record::id($block)\n        AND fn::mt120_document_access(record::id($block), $workspace, $action, $capability);\n};\nDEFINE FUNCTION OVERWRITE fn::mt120_loom_receipt($resource: ", "DEFINE FUNCTION OVERWRITE fn::mt120_loom_receipt($resource: "),
    ("    IF (($event = 'KNOWLEDGE_LOOM_FOLDER_MUTATED' AND $source = 'loom_folder' AND $aggregate = 'loom_folder')\n        OR ($event = 'KNOWLEDGE_LOOM_TAG_MUTATED' AND $source = 'loom_edge' AND $aggregate = 'loom_edge')\n        OR ($event = 'KNOWLEDGE_LOOM_BLOCK_MUTATED' AND $source = 'loom_block' AND $aggregate = 'loom_block')\n        OR ($event = 'KNOWLEDGE_LOOM_BLOCK_INDEXED' AND (($source = 'loom_block_knowledge_bridge' AND $aggregate = 'knowledge_loom_block')\n            OR ($source = 'loom_search_v2' AND $aggregate = 'loom_block_search_index')))\n        OR ($event = 'KNOWLEDGE_LOOM_WIKI_MUTATED' AND $source = 'loom_wiki' AND $aggregate = 'loom_wiki_overlay')\n        OR ($event = 'KNOWLEDGE_PROJECTION_REBUILT' AND $source IN ['project_wiki_compiler', 'project_wiki_drift_checker']\n            AND $aggregate = 'knowledge_wiki' AND $aggregate_id = $wsids[0])\n        OR ($event = 'KNOWLEDGE_QUICK_SWITCHER_RECENT_RECORDED' AND $source = 'quick_switcher_recents' AND $aggregate = 'quick_switcher_recent')\n        OR ($event IN ['AI_EDIT_PROPOSAL_RECORDED', 'AI_EDIT_PROPOSAL_DECIDED'] AND $source IN ['loom_ai_job', 'loom_ai_promotion'] AND $aggregate = 'loom_ai_suggestion')\n        OR ($event IN ['PROMOTION_REQUESTED', 'PROMOTION_ACCEPTED', 'PROMOTION_REJECTED'] AND $source = 'loom_ai_promotion' AND $aggregate = 'loom_ai_promotion')\n        OR ($event = 'KNOWLEDGE_LOOM_CANVAS_BOARD_RECORDED' AND $source = 'loom_canvas_board' AND $aggregate = 'loom_canvas_board'\n            AND $payload.op = 'viewport' AND $resource.resource_kind = 'loom_block'))\n        AND $capability = 'fs.write' AND $action IN ['create', 'update', 'delete'] {\n        IF $resource.resource_kind = 'workspace' AND $resource.external_resource_id = $wsids[0] {\n            RETURN ($write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)\n                    AND fn::mt109_has_workspace_access($wsids[0], $action, 'fs.write'))\n                OR (!$write AND fn::mt109_has_workspace_access($wsids[0], 'read', 'fs.read'));\n        };\n        IF $resource.resource_kind IN ['loom_block', 'rich_document'] AND $action = 'update'\n            AND ($resource.external_resource_id = $payload.block_id OR $resource.external_resource_id = $payload.source_block_id) {\n            LET $block = type::record('loom_blocks', $resource.external_resource_id);\n            RETURN ($write AND $session = $auth.id AND fn::mt109_ledger_access($resource, $session, $capability, $action)\n                    AND fn::mt120_loom_endpoint_access($block, $wsids[0], 'update', 'fs.write'))\n                OR (!$write AND fn::mt120_loom_endpoint_access($block, $wsids[0], 'read', 'fs.read'));\n        };\n    };\n    IF $resource.resource_kind != 'loom_block' OR $resource.external_resource_id != $payload.canvas_block_id\n        OR $capability != 'fs.write' OR $action != 'update'", "    IF $resource.resource_kind != 'loom_block' OR $resource.external_resource_id != $payload.canvas_block_id\n        OR $capability != 'fs.write' OR $action != 'update'"),
    ("DEFINE TABLE OVERWRITE loom_blocks SCHEMAFULL\n    PERMISSIONS FOR select WHERE ((source_rich_document_id = NONE AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'workspace', record::id(workspace_id))) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'rich_document', record::id(source_rich_document_id)) AND fn::mt109_source_read('rich_document', record::id(source_rich_document_id), record::id(workspace_id), 'workspace', record::id(workspace_id)) AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256)) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')) OR (source_rich_document_id = NONE AND fn::mt120_loom_block_access(block_id, record::id(workspace_id), 'read', 'fs.read')) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')) OR (source_rich_document_id = NONE AND content_type = 'view_def' AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read'))\n                FOR create WHERE (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND (fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))) OR (source_rich_document_id = NONE AND content_type IN ['note','file','annotated_file','tag_hub','journal','canvas'] AND $auth != NONE AND created_in_session_id = $auth.id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')) OR (source_rich_document_id = NONE AND content_type = 'view_def' AND $auth != NONE AND created_in_session_id = $auth.id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write'))\n                FOR update WHERE (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')) OR (source_rich_document_id = NONE AND content_type IN ['note','file','annotated_file','tag_hub','journal','canvas'] AND fn::mt120_loom_block_access(block_id, record::id(workspace_id), 'update', 'fs.write')) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')) OR (source_rich_document_id = NONE AND content_type = 'view_def' AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write'))\n                FOR delete WHERE (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND source_rich_document_id.workspace_id = workspace_id AND content_type = 'note' AND fn::mt120_document_delete(block_id, record::id(workspace_id))) OR (source_rich_document_id = NONE AND fn::mt120_loom_block_access(block_id, record::id(workspace_id), 'delete', 'fs.write')) OR fn::mt120_workspace_delete(record::id(workspace_id)) OR (source_rich_document_id = NONE AND content_type = 'view_def' AND fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write'));", "DEFINE TABLE OVERWRITE loom_blocks SCHEMAFULL\n    PERMISSIONS FOR select WHERE ((source_rich_document_id = NONE AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'workspace', record::id(workspace_id))) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'rich_document', record::id(source_rich_document_id)) AND fn::mt109_source_read('rich_document', record::id(source_rich_document_id), record::id(workspace_id), 'workspace', record::id(workspace_id)) AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256)) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')) OR (source_rich_document_id = NONE AND fn::mt120_loom_block_access(block_id, record::id(workspace_id), 'read', 'fs.read')) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))\n                FOR create WHERE (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND (fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))) OR (source_rich_document_id = NONE AND content_type IN ['note','file','annotated_file','tag_hub','journal','canvas'] AND $auth != NONE AND created_in_session_id = $auth.id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write'))\n                FOR update WHERE (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')) OR (source_rich_document_id = NONE AND content_type IN ['note','file','annotated_file','tag_hub','journal','canvas'] AND fn::mt120_loom_block_access(block_id, record::id(workspace_id), 'update', 'fs.write')) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))\n                FOR delete WHERE (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND source_rich_document_id.workspace_id = workspace_id AND content_type = 'note' AND fn::mt120_document_delete(block_id, record::id(workspace_id))) OR (source_rich_document_id = NONE AND fn::mt120_loom_block_access(block_id, record::id(workspace_id), 'delete', 'fs.write')) OR fn::mt120_workspace_delete(record::id(workspace_id));"),
    ("DEFINE TABLE OVERWRITE loom_edges SCHEMAFULL\n    PERMISSIONS FOR select WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read') OR (last_actor_id != 'knowledge_rich_document_backlink_projection' AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND fn::mt120_loom_endpoint_access(source_block_id, record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_loom_endpoint_access(target_block_id, record::id(workspace_id), 'read', 'fs.read'))\n                FOR create WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read') OR (last_actor_id != 'knowledge_rich_document_backlink_projection' AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND fn::mt120_loom_endpoint_access(source_block_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_loom_endpoint_access(target_block_id, record::id(workspace_id), 'read', 'fs.read'))\n                FOR update WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read') OR (last_actor_id != 'knowledge_rich_document_backlink_projection' AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND fn::mt120_loom_endpoint_access(source_block_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_loom_endpoint_access(target_block_id, record::id(workspace_id), 'read', 'fs.read'))\n                FOR delete WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read') OR fn::mt120_workspace_delete(record::id(workspace_id)) OR (last_actor_id != 'knowledge_rich_document_backlink_projection' AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND fn::mt120_loom_endpoint_access(source_block_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_loom_endpoint_access(target_block_id, record::id(workspace_id), 'read', 'fs.read'));", "DEFINE TABLE OVERWRITE loom_edges SCHEMAFULL\n    PERMISSIONS FOR select WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')\n                FOR update WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')\n                FOR delete WHERE source_document_id != NONE AND source_block_id.source_rich_document_id != NONE AND record::id(source_block_id.source_rich_document_id) = source_document_id AND source_block_id.workspace_id = workspace_id AND target_block_id.workspace_id = workspace_id AND target_block_id.source_rich_document_id != NONE AND edge_type = 'mention' AND last_actor_kind = 'SYSTEM' AND last_actor_id = 'knowledge_rich_document_backlink_projection' AND fn::mt120_document_access(source_document_id, record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_document_access(record::id(target_block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read') OR fn::mt120_workspace_delete(record::id(workspace_id));"),
    ("DEFINE TABLE OVERWRITE loom_block_search_index SCHEMAFULL\n    PERMISSIONS FOR select WHERE (block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')) OR (block_id.source_rich_document_id = NONE AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'read', 'fs.read')) OR (block_id.source_rich_document_id = NONE AND block_id.content_type = 'view_def' AND block_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read'))\n                FOR create WHERE (block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND (fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))) OR (block_id.source_rich_document_id = NONE AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'create', 'fs.write')) OR (block_id.source_rich_document_id = NONE AND block_id.content_type = 'view_def' AND block_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write'))\n                FOR update WHERE (block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')) OR (block_id.source_rich_document_id = NONE AND block_id.workspace_id = workspace_id AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'update', 'fs.write')) OR (block_id.source_rich_document_id = NONE AND block_id.content_type = 'view_def' AND block_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write'))\n                FOR delete WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id)) OR (block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND fn::mt120_document_delete(record::id(block_id.source_rich_document_id), record::id(workspace_id)));", "DEFINE TABLE OVERWRITE loom_block_search_index SCHEMAFULL\n    PERMISSIONS FOR select WHERE (block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')) OR (block_id.source_rich_document_id = NONE AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'read', 'fs.read'))\n                FOR create WHERE (block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND (fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))) OR (block_id.source_rich_document_id = NONE AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'create', 'fs.write'))\n                FOR update WHERE (block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')) OR (block_id.source_rich_document_id = NONE AND block_id.workspace_id = workspace_id AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'update', 'fs.write'))\n                FOR delete WHERE block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND block_id.source_rich_document_id.workspace_id = workspace_id AND block_id.source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(block_id.source_rich_document_id), record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id)) OR (block_id.source_rich_document_id != NONE AND block_id.workspace_id = workspace_id AND fn::mt120_document_delete(record::id(block_id.source_rich_document_id), record::id(workspace_id)));"),
    ("DEFINE TABLE OVERWRITE loom_block_knowledge_bridge SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'read', 'fs.read') OR (block_id.content_type = 'view_def' AND block_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read'))\n                FOR create WHERE block_id.workspace_id = workspace_id AND entity_id.workspace_id = workspace_id AND entity_id.entity_kind = 'loom_block' AND entity_id.entity_key = record::id(block_id) AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'create', 'fs.write') OR (block_id.content_type = 'view_def' AND block_id.workspace_id = workspace_id AND entity_id.workspace_id = workspace_id AND entity_id.entity_kind = 'loom_block' AND entity_id.entity_key = record::id(block_id) AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write'))\n                FOR update NONE FOR delete NONE;", "DEFINE TABLE OVERWRITE loom_block_knowledge_bridge SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE block_id.workspace_id = workspace_id AND entity_id.workspace_id = workspace_id AND entity_id.entity_kind = 'loom_block' AND entity_id.entity_key = record::id(block_id) AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'create', 'fs.write')\n                FOR update NONE FOR delete NONE;"),
    ("DEFINE TABLE OVERWRITE knowledge_entities SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_entity_read(id) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND fn::mt120_loom_block_access(entity_key, record::id(workspace_id), 'read', 'fs.read')) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND type::record('loom_blocks', entity_key).content_type = 'view_def' AND type::record('loom_blocks', entity_key).workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')) FOR create WHERE fn::mt120_entity_write(id, primary_source_id, workspace_id) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND fn::mt120_loom_block_access(entity_key, record::id(workspace_id), 'create', 'fs.write')) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND type::record('loom_blocks', entity_key).content_type = 'view_def' AND type::record('loom_blocks', entity_key).workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')) FOR update WHERE fn::mt120_entity_write(id, primary_source_id, workspace_id) FOR delete NONE;", "DEFINE TABLE OVERWRITE knowledge_entities SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_entity_read(id) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND fn::mt120_loom_block_access(entity_key, record::id(workspace_id), 'read', 'fs.read')) FOR create WHERE fn::mt120_entity_write(id, primary_source_id, workspace_id) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND fn::mt120_loom_block_access(entity_key, record::id(workspace_id), 'create', 'fs.write')) FOR update WHERE fn::mt120_entity_write(id, primary_source_id, workspace_id) FOR delete NONE;"),
    ("DEFINE TABLE OVERWRITE loom_canvas_boards SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE block_id.workspace_id = workspace_id AND block_id.content_type = 'canvas' AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'create', 'fs.write')\n                FOR update WHERE block_id.workspace_id = workspace_id AND block_id.content_type = 'canvas' AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'update', 'fs.write')\n                FOR delete WHERE block_id.workspace_id = workspace_id AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'delete', 'fs.write');", "DEFINE TABLE OVERWRITE loom_canvas_boards SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE block_id.workspace_id = workspace_id AND block_id.content_type = 'canvas' AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'create', 'fs.write')\n                FOR update NONE\n                FOR delete WHERE block_id.workspace_id = workspace_id AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'delete', 'fs.write');"),
    ("DEFINE TABLE OVERWRITE loom_canvas_placements SCHEMAFULL\n    PERMISSIONS FOR select WHERE (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'read', 'fs.read') OR fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write')) AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n                FOR create WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n                FOR update WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n                FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id)) OR (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read'))));", "DEFINE TABLE OVERWRITE loom_canvas_placements SCHEMAFULL\n    PERMISSIONS FOR select WHERE (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'read', 'fs.read') OR fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write')) AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n                FOR create WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n                FOR update NONE\n                FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id)) OR (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read'))));"),
    ("DEFINE TABLE OVERWRITE loom_canvas_visual_edges SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_loom_endpoint_access(from_placement_id.placed_block_id, record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_loom_endpoint_access(to_placement_id.placed_block_id, record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND from_placement_id.canvas_block_id = canvas_block_id AND to_placement_id.canvas_block_id = canvas_block_id AND from_placement_id.workspace_id = workspace_id AND to_placement_id.workspace_id = workspace_id AND fn::mt120_loom_endpoint_access(from_placement_id.placed_block_id, record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_loom_endpoint_access(to_placement_id.placed_block_id, record::id(workspace_id), 'read', 'fs.read')\n                FOR update NONE\n                FOR delete WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));", "DEFINE TABLE OVERWRITE loom_canvas_visual_edges SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_loom_block_access(record::id(from_placement_id.placed_block_id), record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_loom_block_access(record::id(to_placement_id.placed_block_id), record::id(workspace_id), 'read', 'fs.read')\n                FOR create, update NONE\n                FOR delete WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));"),
    ("DEFINE TABLE OVERWRITE loom_block_view_fr_outbox SCHEMAFULL PERMISSIONS FOR select WHERE block_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create WHERE block_id.workspace_id = workspace_id AND block_id.content_type = 'view_def' AND (fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write') OR fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')) FOR update WHERE block_id.workspace_id = workspace_id AND block_id.content_type = 'view_def' AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id));", "DEFINE TABLE OVERWRITE loom_block_view_fr_outbox SCHEMAFULL PERMISSIONS FOR select, create, update NONE FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id));"),
    ("DEFINE TABLE OVERWRITE assets SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write') FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));", "DEFINE TABLE OVERWRITE assets SCHEMAFULL PERMISSIONS NONE;"),
    ("DEFINE TABLE OVERWRITE media_asset_tiers SCHEMAFULL PERMISSIONS FOR select WHERE asset_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create WHERE asset_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') FOR update WHERE asset_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));", "DEFINE TABLE OVERWRITE media_asset_tiers SCHEMAFULL PERMISSIONS NONE;"),
    ("DEFINE TABLE OVERWRITE loom_folders SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create WHERE (parent_folder_id = NONE OR parent_folder_id.workspace_id = workspace_id) AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write') FOR update WHERE (parent_folder_id = NONE OR parent_folder_id.workspace_id = workspace_id) AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));", "DEFINE TABLE OVERWRITE loom_folders SCHEMAFULL PERMISSIONS NONE;"),
    ("DEFINE TABLE OVERWRITE loom_folder_members SCHEMAFULL PERMISSIONS FOR select WHERE folder_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') AND fn::mt120_loom_endpoint_access(block_id, record::id(workspace_id), 'read', 'fs.read') FOR create WHERE folder_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_loom_endpoint_access(block_id, record::id(workspace_id), 'read', 'fs.read') FOR update WHERE folder_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_loom_endpoint_access(block_id, record::id(workspace_id), 'read', 'fs.read') FOR delete WHERE (folder_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')) OR fn::mt120_workspace_delete(record::id(workspace_id));", "DEFINE TABLE OVERWRITE loom_folder_members SCHEMAFULL PERMISSIONS NONE;"),
    ("DEFINE TABLE OVERWRITE storage_graph_anchors SCHEMAFULL PERMISSIONS FOR select WHERE graph_kind = 'loom_folder_tree' AND anchor_key = 'loom_folder_tree|' + scope_key AND record::id(id) = anchor_key AND fn::mt109_has_workspace_access(scope_key, 'read', 'fs.read') FOR create, update WHERE graph_kind = 'loom_folder_tree' AND anchor_key = 'loom_folder_tree|' + scope_key AND record::id(id) = anchor_key AND fn::mt109_has_workspace_access(scope_key, 'update', 'fs.write') FOR delete NONE;", "DEFINE TABLE OVERWRITE storage_graph_anchors SCHEMAFULL PERMISSIONS NONE;"),
    ("DEFINE TABLE OVERWRITE knowledge_wiki_projections SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write') FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));", "DEFINE TABLE OVERWRITE knowledge_wiki_projections SCHEMAFULL PERMISSIONS NONE;"),
    ("DEFINE TABLE OVERWRITE loom_wiki_overlays SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write') FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));", "DEFINE TABLE OVERWRITE loom_wiki_overlays SCHEMAFULL PERMISSIONS NONE;"),
    ("DEFINE TABLE OVERWRITE knowledge_quick_switcher_recents SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id));", "DEFINE TABLE OVERWRITE knowledge_quick_switcher_recents SCHEMAFULL PERMISSIONS NONE;"),
    ("DEFINE TABLE OVERWRITE loom_collections SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write') FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));", "DEFINE TABLE OVERWRITE loom_collections SCHEMAFULL PERMISSIONS NONE;"),
    ("DEFINE TABLE OVERWRITE loom_collection_members SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(collection_id.workspace_id), 'read', 'fs.read') FOR create, update WHERE asset_id.workspace_id = collection_id.workspace_id AND fn::mt109_has_workspace_access(record::id(collection_id.workspace_id), 'update', 'fs.write') FOR delete WHERE fn::mt109_has_workspace_access(record::id(collection_id.workspace_id), 'update', 'fs.write') OR fn::mt120_workspace_delete(record::id(collection_id.workspace_id));", "DEFINE TABLE OVERWRITE loom_collection_members SCHEMAFULL PERMISSIONS NONE;"),
    ("DEFINE TABLE OVERWRITE loom_ai_suggestions SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write') FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id));", "DEFINE TABLE OVERWRITE loom_ai_suggestions SCHEMAFULL PERMISSIONS NONE;"),
];

/// Revision-160 standalone LoomBlock update authorization, reverted after the MT-109 C3/C2 deltas
/// (text in its post-01df5ebf form; [`MT109_C1_SCHEMA_DELTAS`] then restores the revision-159 form).
const STANDALONE_LOOM_UPDATE_SCHEMA_DELTAS: [(&str, &str); 2] = [
    (
        "FOR update WHERE (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')) OR (source_rich_document_id = NONE AND content_type IN ['note','file','annotated_file','tag_hub','journal','canvas'] AND fn::mt120_loom_block_access(block_id, record::id(workspace_id), 'update', 'fs.write'))",
        "FOR update WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')",
    ),
    (
        "        IF $event = 'UPDATE' AND $before.source_rich_document_id = NONE\n            AND ($after.source_rich_document_id != NONE OR $after.workspace_id != $before.workspace_id\n                OR $after.content_type != $before.content_type) {\n            THROW 'HSK-403-PROTECTED-RESOURCE';\n        };\n",
        "",
    ),
];
/// MT-109 C1 schema deltas committed after the revision-158/159 pins (456dc63a): edb54c0e
/// (workspace reconciliation bootstrap guard), c792b8a2 (Canvas board owner delete), 64ca7c82
/// (record-user-only reconciliation event) and 01df5ebf (every spec Loom content type). Hunks inside
/// the dropped `mt109_workspace_reconciliation_queue` event need no pair. Applied last, on the
/// output of [`restore_pre_standalone_loom_update_schema`], so the revision-157 chain in
/// [`pre_account_setup_schema`] keeps operating on the post-01df5ebf text it was written for.
const MT109_C1_SCHEMA_DELTAS: &[(&str, &str)] = &[
    ("    PERMISSIONS FOR select WHERE ((source_rich_document_id = NONE AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'workspace', record::id(workspace_id))) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'rich_document', record::id(source_rich_document_id)) AND fn::mt109_source_read('rich_document', record::id(source_rich_document_id), record::id(workspace_id), 'workspace', record::id(workspace_id)) AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256)) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')) OR (source_rich_document_id = NONE AND fn::mt120_loom_block_access(block_id, record::id(workspace_id), 'read', 'fs.read')) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))\n                FOR create WHERE (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND (fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))) OR (source_rich_document_id = NONE AND content_type IN ['note','file','annotated_file','tag_hub','journal','canvas'] AND $auth != NONE AND created_in_session_id = $auth.id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write'))\n                FOR update WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write') OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))\n", "    PERMISSIONS FOR select WHERE ((source_rich_document_id = NONE AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'workspace', record::id(workspace_id))) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND fn::mt109_source_read('loom_block', block_id, record::id(workspace_id), 'rich_document', record::id(source_rich_document_id)) AND fn::mt109_source_read('rich_document', record::id(source_rich_document_id), record::id(workspace_id), 'workspace', record::id(workspace_id)) AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256)) OR (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'read', 'fs.read')) OR (source_rich_document_id = NONE AND fn::mt120_loom_block_access(block_id, record::id(workspace_id), 'read', 'fs.read'))\n                FOR create WHERE (source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND (fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'create', 'fs.write') OR fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write'))) OR (source_rich_document_id = NONE AND content_type IN ['note','canvas'] AND $auth != NONE AND created_in_session_id = $auth.id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write'))\n                FOR update WHERE source_rich_document_id != NONE AND record::id(source_rich_document_id) = block_id AND content_type = 'note' AND source_rich_document_id.workspace_id = workspace_id AND source_rich_document_id.deleted_at = NONE AND content_hash = source_rich_document_id.content_sha256 AND fn::mt120_document_access(record::id(source_rich_document_id), record::id(workspace_id), 'update', 'fs.write')\n"),
    ("                FOR delete WHERE block_id.workspace_id = workspace_id AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'delete', 'fs.write');\n", "                FOR delete NONE;\n"),
    ("    PERMISSIONS FOR select WHERE (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'read', 'fs.read') OR fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write')) AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n                FOR create WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n", "    PERMISSIONS FOR select WHERE (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'read', 'fs.read') OR fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write')) AND fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')\n"),
    ("                FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id)) OR (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read'))));\n", "                FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id)) OR (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read'));\n"),
    ("              AND $payload.block_id != NONE AND $payload.content_type IN ['note', 'file', 'annotated_file', 'tag_hub', 'journal', 'canvas']\n", "              AND $payload.block_id != NONE AND $payload.content_type IN ['note', 'canvas']\n"),
    ("            AND $block.content_type IN ['note', 'file', 'annotated_file', 'tag_hub', 'journal', 'canvas']\n", "            AND $block.content_type IN ['note', 'canvas']\n"),
];
/// MT-154 (C4) authority block appended to schema.surql; stripped whole by its markers.
const MT154_AUTHORITY_BLOCK_BEGIN: &str = "\n-- MT154_AUTHORITY_BEGIN\n";
const MT154_AUTHORITY_BLOCK_END: &str = "-- MT154_AUTHORITY_END\n";
/// MT-154 (C4) schema deltas outside the MT154 authority block, as (current, previous) pairs
/// against schema.surql at 0cfbff64. Reverted FIRST (before C3, C2, C1). Append new pairs here;
/// `Handshake_Artifacts/WP-KERNEL-012/MT-154/kb-c4/scripts/lineage_check.js` derives and verifies
/// them.
const MT154_SCHEMA_DELTAS: &[(&str, &str)] = &[
    ("IF array::len(SELECT id FROM knowledge_semantic_catalog_entries WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_boards", "IF array::len(SELECT id FROM knowledge_semantic_catalog_entries WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_boards"),
    ("-- MT-154 (02-system-architecture.md:2758/2773/2776, LM-RLS-001/002): legacy canvases are workspace-scoped;\n-- viewers read, members create/edit, admins delete; an owner's workspace delete may remove them.\nDEFINE TABLE OVERWRITE canvases SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')\n                FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')\n                FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write')\n                    OR fn::mt120_workspace_delete(record::id(workspace_id));\n", "DEFINE TABLE OVERWRITE canvases SCHEMAFULL PERMISSIONS NONE;\n"),
    ("-- MT-154: canvas children inherit their canvas's workspace authority. Replacing a canvas graph is an edit\n-- of the canvas (PUT /canvases/:id authorizes update), so child rows are removable by update or delete.\nDEFINE TABLE OVERWRITE canvas_nodes SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(canvas_id.workspace_id), 'read', 'fs.read')\n                FOR create WHERE fn::mt109_has_workspace_access(record::id(canvas_id.workspace_id), 'update', 'fs.write')\n                FOR update WHERE fn::mt109_has_workspace_access(record::id(canvas_id.workspace_id), 'update', 'fs.write')\n                FOR delete WHERE fn::mt109_has_workspace_access(record::id(canvas_id.workspace_id), 'update', 'fs.write')\n                    OR fn::mt109_has_workspace_access(record::id(canvas_id.workspace_id), 'delete', 'fs.write')\n                    OR fn::mt120_workspace_delete(record::id(canvas_id.workspace_id));\n", "DEFINE TABLE OVERWRITE canvas_nodes SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE canvas_edges SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(canvas_id.workspace_id), 'read', 'fs.read')\n                FOR create WHERE fn::mt109_has_workspace_access(record::id(canvas_id.workspace_id), 'update', 'fs.write')\n                FOR update WHERE fn::mt109_has_workspace_access(record::id(canvas_id.workspace_id), 'update', 'fs.write')\n                FOR delete WHERE fn::mt109_has_workspace_access(record::id(canvas_id.workspace_id), 'update', 'fs.write')\n                    OR fn::mt109_has_workspace_access(record::id(canvas_id.workspace_id), 'delete', 'fs.write')\n                    OR fn::mt120_workspace_delete(record::id(canvas_id.workspace_id));\n", "DEFINE TABLE OVERWRITE canvas_edges SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE ai_jobs SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_job_access(entity_refs, job_inputs, 'read', 'fs.read') OR fn::mt154_job_access(entity_refs, job_inputs, 'read', 'fr.read') FOR create WHERE fn::mt154_job_access(entity_refs, job_inputs, 'create', 'fs.write') OR (job_kind = 'debug_bundle_export' AND fn::mt154_job_access(entity_refs, job_inputs, 'read', 'fr.read')) FOR update WHERE fn::mt154_job_access(entity_refs, job_inputs, 'update', 'fs.write') OR (job_kind = 'debug_bundle_export' AND fn::mt154_job_access(entity_refs, job_inputs, 'read', 'fr.read')) FOR delete NONE;\n", "DEFINE TABLE OVERWRITE ai_jobs SCHEMAFULL PERMISSIONS NONE;\n"),
    ("-- MT-159 (02-system-architecture.md:2773; every job kind under the account session): a job-bound model\n-- session and its checkpoints/messages follow the job workspace grant (fn::mt154_job_access, as\n-- workflow_runs); unbound (job_id NONE) sessions stay root-only.\nDEFINE TABLE OVERWRITE model_sessions SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_job_access(job_id.entity_refs, job_id.job_inputs, 'read', 'fs.read') OR fn::mt154_job_access(job_id.entity_refs, job_id.job_inputs, 'read', 'fr.read') FOR create, update WHERE fn::mt154_job_access(job_id.entity_refs, job_id.job_inputs, 'update', 'fs.write') FOR delete NONE;\n", "DEFINE TABLE OVERWRITE model_sessions SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE model_session_checkpoints SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_job_access(session_id.job_id.entity_refs, session_id.job_id.job_inputs, 'read', 'fs.read') OR fn::mt154_job_access(session_id.job_id.entity_refs, session_id.job_id.job_inputs, 'read', 'fr.read') FOR create, update WHERE fn::mt154_job_access(session_id.job_id.entity_refs, session_id.job_id.job_inputs, 'update', 'fs.write') FOR delete NONE;\n", "DEFINE TABLE OVERWRITE model_session_checkpoints SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE model_session_messages SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_job_access(session_id.job_id.entity_refs, session_id.job_id.job_inputs, 'read', 'fs.read') OR fn::mt154_job_access(session_id.job_id.entity_refs, session_id.job_id.job_inputs, 'read', 'fr.read') FOR create, update WHERE fn::mt154_job_access(session_id.job_id.entity_refs, session_id.job_id.job_inputs, 'update', 'fs.write') FOR delete NONE;\n", "DEFINE TABLE OVERWRITE model_session_messages SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE workflow_runs SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_job_access(job_id.entity_refs, job_id.job_inputs, 'read', 'fs.read') OR fn::mt154_job_access(job_id.entity_refs, job_id.job_inputs, 'read', 'fr.read') FOR create, update WHERE fn::mt154_job_access(job_id.entity_refs, job_id.job_inputs, 'update', 'fs.write') OR (job_id.job_kind = 'debug_bundle_export' AND fn::mt154_job_access(job_id.entity_refs, job_id.job_inputs, 'read', 'fr.read')) FOR delete NONE;\n", "DEFINE TABLE OVERWRITE workflow_runs SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE workflow_node_executions SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_job_access(workflow_run_id.job_id.entity_refs, workflow_run_id.job_id.job_inputs, 'read', 'fs.read') OR fn::mt154_job_access(workflow_run_id.job_id.entity_refs, workflow_run_id.job_id.job_inputs, 'read', 'fr.read') FOR create, update WHERE fn::mt154_job_access(workflow_run_id.job_id.entity_refs, workflow_run_id.job_id.job_inputs, 'update', 'fs.write') OR (workflow_run_id.job_id.job_kind = 'debug_bundle_export' AND fn::mt154_job_access(workflow_run_id.job_id.entity_refs, workflow_run_id.job_id.job_inputs, 'read', 'fr.read')) FOR delete NONE;\n", "DEFINE TABLE OVERWRITE workflow_node_executions SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE FIELD OVERWRITE block_id ON TABLE loom_blocks TYPE string ASSERT $value = record::id($this.id) AND ($before = NONE OR fn::mt153_loom_identity_unchanged($this));\n", "DEFINE FIELD OVERWRITE block_id ON TABLE loom_blocks TYPE string ASSERT $value = record::id($this.id);\n"),
    ("-- MT-154 (02-system-architecture.md:2758/2773/2776, LM-RLS-001/002): calendar rows are workspace-scoped;\n-- viewers read, members create/edit, admins delete; an owner's workspace delete may remove them.\nDEFINE TABLE OVERWRITE calendar_sources SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')\n                FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')\n                FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write')\n                    OR fn::mt120_workspace_delete(record::id(workspace_id));\n", "DEFINE TABLE OVERWRITE calendar_sources SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE calendar_events SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')\n                FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')\n                FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write')\n                    OR fn::mt120_workspace_delete(record::id(workspace_id));\n", "DEFINE TABLE OVERWRITE calendar_events SCHEMAFULL PERMISSIONS NONE;\n"),
    ("-- MT-154 (D-154-3): account-owned; owner_account_id stamped from $auth at create (NONE for root/system\n-- writers, which a record user never sees).\nDEFINE TABLE OVERWRITE work_packets SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create WHERE fn::mt154_account_row(owner_account_id, 'fs.write') AND fn::mt159_locus_key_is_own(id) FOR update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE work_packets TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\nDEFINE FIELD OVERWRITE wp_id ON TABLE work_packets TYPE string ASSERT $value = fn::mt159_locus_key_id(record::id($this.id));\n", "DEFINE TABLE OVERWRITE work_packets SCHEMAFULL PERMISSIONS NONE;\nDEFINE FIELD OVERWRITE wp_id ON TABLE work_packets TYPE string ASSERT $value = record::id($this.id);\n"),
    ("DEFINE INDEX OVERWRITE pk_work_packets ON TABLE work_packets FIELDS owner_account_id, wp_id UNIQUE;\n", "DEFINE INDEX OVERWRITE pk_work_packets ON TABLE work_packets FIELDS wp_id UNIQUE;\n"),
    ("DEFINE TABLE OVERWRITE dependencies SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create WHERE fn::mt154_account_row(owner_account_id, 'fs.write') AND from_wp_id.owner_account_id = owner_account_id AND to_wp_id.owner_account_id = owner_account_id AND fn::mt159_locus_key_is_own(id) FOR update WHERE fn::mt154_account_row(owner_account_id, 'fs.write') AND from_wp_id.owner_account_id = owner_account_id AND to_wp_id.owner_account_id = owner_account_id FOR delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE dependencies TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\nDEFINE FIELD OVERWRITE dependency_id ON TABLE dependencies TYPE string ASSERT $value = fn::mt159_locus_key_id(record::id($this.id)) AND string::trim($value) != '';\n", "DEFINE TABLE OVERWRITE dependencies SCHEMAFULL PERMISSIONS NONE;\nDEFINE FIELD OVERWRITE dependency_id ON TABLE dependencies TYPE string ASSERT $value = record::id($this.id) AND string::trim($value) != '';\n"),
    ("DEFINE INDEX OVERWRITE pk_dependencies ON TABLE dependencies FIELDS owner_account_id, dependency_id UNIQUE;\n", "DEFINE INDEX OVERWRITE pk_dependencies ON TABLE dependencies FIELDS dependency_id UNIQUE;\n"),
    ("DEFINE TABLE OVERWRITE micro_tasks SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create WHERE fn::mt154_account_row(owner_account_id, 'fs.write') AND fn::mt159_locus_key_is_own(id) FOR update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE micro_tasks TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\nDEFINE FIELD OVERWRITE mt_id ON TABLE micro_tasks TYPE string ASSERT $value = fn::mt159_locus_key_id(record::id($this.id));\n", "DEFINE TABLE OVERWRITE micro_tasks SCHEMAFULL PERMISSIONS NONE;\nDEFINE FIELD OVERWRITE mt_id ON TABLE micro_tasks TYPE string ASSERT $value = record::id($this.id);\n"),
    ("DEFINE INDEX OVERWRITE pk_micro_tasks ON TABLE micro_tasks FIELDS owner_account_id, mt_id UNIQUE;\n", "DEFINE INDEX OVERWRITE pk_micro_tasks ON TABLE micro_tasks FIELDS mt_id UNIQUE;\n"),
    ("DEFINE TABLE OVERWRITE mt_iterations SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create WHERE fn::mt154_account_row(owner_account_id, 'fs.write') AND mt_id.owner_account_id = owner_account_id AND fn::mt159_locus_key_is_own(id) FOR update WHERE fn::mt154_account_row(owner_account_id, 'fs.write') AND mt_id.owner_account_id = owner_account_id FOR delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE mt_iterations TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\nDEFINE FIELD OVERWRITE iteration_id ON TABLE mt_iterations TYPE string ASSERT $value = fn::mt159_locus_key_id(record::id($this.id));\n", "DEFINE TABLE OVERWRITE mt_iterations SCHEMAFULL PERMISSIONS NONE;\nDEFINE FIELD OVERWRITE iteration_id ON TABLE mt_iterations TYPE string ASSERT $value = record::id($this.id);\n"),
    ("DEFINE INDEX OVERWRITE pk_mt_iterations ON TABLE mt_iterations FIELDS owner_account_id, iteration_id UNIQUE;\n", "DEFINE INDEX OVERWRITE pk_mt_iterations ON TABLE mt_iterations FIELDS iteration_id UNIQUE;\n"),
    ("DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL\n    PERMISSIONS FOR select WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_index_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_loom_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt154_workspace_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt154_account_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt157_breakpoint_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false)\n                FOR create WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_index_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_loom_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt154_workspace_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt154_account_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt157_breakpoint_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true)\n                FOR update, delete NONE;\n", "DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL\n    PERMISSIONS FOR select WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_index_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_loom_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false)\n                FOR create WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_index_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_loom_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true)\n                FOR update, delete NONE;\n"),
    ("DEFINE TABLE OVERWRITE kernel_crdt_updates SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_document_access(document_id, workspace_id, 'read', 'fs.read') FOR create WHERE fn::mt120_document_access(document_id, workspace_id, 'update', 'fs.write') AND event_ledger_event_id.authority_session_id = $auth.id AND event_ledger_event_id.wsids = [workspace_id] FOR update NONE FOR delete WHERE fn::mt109_has_workspace_access(workspace_id, 'delete', 'fs.write');\n", "DEFINE TABLE OVERWRITE kernel_crdt_updates SCHEMAFULL PERMISSIONS NONE;\n"),
    ("-- MT-154 (D-154-3; Master Spec 02-system-architecture.md:2740/:2751): every atelier_* row is an\n-- account-owned ProtectedResource. owner_account_id is stamped from $auth at create (NONE for root/system\n-- writers, which no record user can see) and is READONLY; fn::mt154_account_row gates every operation.\nDEFINE TABLE OVERWRITE atelier_character SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_character TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_character SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_sheet_version SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_sheet_version TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_sheet_version SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_media_asset SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_media_asset TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_media_asset SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_event SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_event TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_event SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_intake_batch SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_intake_batch TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_intake_batch SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_intake_item SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_intake_item TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_intake_item SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_collection SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_collection TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_collection SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_collection_item SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_collection_item TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_collection_item SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_contact_sheet SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_contact_sheet TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_contact_sheet SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_tag SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_tag TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_tag SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_character_tag SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_character_tag TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_character_tag SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_tag_rule SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_tag_rule TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_tag_rule SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_similarity_projection SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_similarity_projection TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_similarity_projection SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_export_request SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_export_request TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_export_request SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_export_result SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_export_result TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_export_result SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_export_manifest_entry SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_export_manifest_entry TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_export_manifest_entry SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_media_annotation SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_media_annotation TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_media_annotation SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_preference SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_preference TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_preference SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_pose_rig SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_pose_rig TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_pose_rig SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_pose_head_pose SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_pose_head_pose TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_pose_head_pose SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_pose_calibration SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_pose_calibration TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_pose_calibration SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_identity_profile SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_identity_profile TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_identity_profile SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_comfy_bridge_probe SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_comfy_bridge_probe TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_comfy_bridge_probe SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_comfy_capability_registration SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_comfy_capability_registration TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_comfy_capability_registration SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_comfy_declared_output SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_comfy_declared_output TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_comfy_declared_output SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_comfy_capability_reject SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_comfy_capability_reject TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_comfy_capability_reject SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_comfy_intake_output SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_comfy_intake_output TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_comfy_intake_output SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_comfy_fallback_marker SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_comfy_fallback_marker TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_comfy_fallback_marker SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_sourcing_spec SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_sourcing_spec TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_sourcing_spec SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_handler_version_matrix SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_handler_version_matrix TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_handler_version_matrix SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_sourcing_binding_decision SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_sourcing_binding_decision TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_sourcing_binding_decision SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_version_mismatch_receipt SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_version_mismatch_receipt TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_version_mismatch_receipt SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_sourcing_ingestion_receipt SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_sourcing_ingestion_receipt TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_sourcing_ingestion_receipt SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_media_probe_report SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_media_probe_report TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_media_probe_report SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_transcript_artifact SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_transcript_artifact TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_transcript_artifact SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_caption_artifact SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_caption_artifact TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_caption_artifact SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_transcript_receipt SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_transcript_receipt TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_transcript_receipt SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_md_output_root SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_md_output_root TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_md_output_root SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_md_allowlist_policy SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_md_allowlist_policy TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_md_allowlist_policy SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_md_auth_context SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_md_auth_context TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_md_auth_context SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_md_download_session SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_md_download_session TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_md_download_session SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_md_item_state SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_md_item_state TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_md_item_state SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_md_checkpoint SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_md_checkpoint TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_md_checkpoint SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_md_session_receipt SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_md_session_receipt TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_md_session_receipt SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_command_corpus_entry SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_catalog_read(owner_account_id) FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_command_corpus_entry TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_command_corpus_entry SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_command_corpus_blocked SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_catalog_read(owner_account_id) FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_command_corpus_blocked TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_command_corpus_blocked SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_command_corpus_parity_report SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_catalog_read(owner_account_id) FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_command_corpus_parity_report TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_command_corpus_parity_report SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_stealth_window SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_stealth_window TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_stealth_window SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_stealth_ref SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_stealth_ref TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_stealth_ref SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_stealth_capture SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_stealth_capture TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_stealth_capture SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_sheet_parse_snapshot SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_sheet_parse_snapshot TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_sheet_parse_snapshot SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_bulk_operation_receipt SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_bulk_operation_receipt TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_bulk_operation_receipt SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_trash_marker SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_trash_marker TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_trash_marker SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_source_evidence_record SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_source_evidence_record TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_source_evidence_record SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_anchor_verification_record SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_anchor_verification_record TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_anchor_verification_record SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_media_review_metadata SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_media_review_metadata TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_media_review_metadata SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_media_derivative SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_media_derivative TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_media_derivative SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_similarity_rebuild_job SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_similarity_rebuild_job TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_similarity_rebuild_job SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_ai_tag_suggestion SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_ai_tag_suggestion TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_ai_tag_suggestion SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_media_sidecar SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_media_sidecar TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_media_sidecar SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_filesystem_health_check SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_filesystem_health_check TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_filesystem_health_check SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_filesystem_health_finding SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_filesystem_health_finding TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_filesystem_health_finding SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_image_import_request SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_image_import_request TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_image_import_request SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_media_source_provenance_ref SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_media_source_provenance_ref TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_media_source_provenance_ref SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_intake_item_rejection_audit SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_intake_item_rejection_audit TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_intake_item_rejection_audit SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_export_intake_link SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_export_intake_link TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_export_intake_link SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_media_asset_tag SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_media_asset_tag TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_media_asset_tag SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_collection_metadata_application SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_collection_metadata_application TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_collection_metadata_application SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_contact_sheet_svg_artifact SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_contact_sheet_svg_artifact TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_contact_sheet_svg_artifact SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_contact_sheet_raster_export_plan SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_contact_sheet_raster_export_plan TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_contact_sheet_raster_export_plan SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_character_document SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_character_document TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_character_document SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_character_document_version SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_character_document_version TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_character_document_version SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_story_card SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_story_card TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_story_card SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_story_beat SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_story_beat TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_story_beat SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_character_script SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_character_script TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_character_script SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_bracket_link_projection SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_bracket_link_projection TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_bracket_link_projection SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_moodboard SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_moodboard TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_moodboard SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_moodboard_operation_receipt SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_moodboard_operation_receipt TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_moodboard_operation_receipt SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_moodboard_export_request SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_moodboard_export_request TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_moodboard_export_request SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_character_relationship SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_character_relationship TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_character_relationship SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_saved_search SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_saved_search TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_saved_search SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_saved_search_retrieval_projection SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_saved_search_retrieval_projection TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_saved_search_retrieval_projection SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_web_portfolio_export_request SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_web_portfolio_export_request TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_web_portfolio_export_request SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_web_portfolio_export_result SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_web_portfolio_export_result TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_web_portfolio_export_result SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_backup_manifest SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_backup_manifest TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_backup_manifest SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_backup_restore_preflight SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_backup_restore_preflight TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_backup_restore_preflight SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_state_probe_catalog_entry SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_state_probe_catalog_entry TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_state_probe_catalog_entry SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_action_receipt SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_action_receipt TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_action_receipt SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_reset_operation SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_reset_operation TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_reset_operation SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_orphan_manifest SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_orphan_manifest TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_orphan_manifest SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_orphan_manifest_item SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_orphan_manifest_item TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_orphan_manifest_item SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_pose_sidecar SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_pose_sidecar TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_pose_sidecar SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_pose_context_state SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_pose_context_state TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_pose_context_state SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_pose_workspace_rig_state SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_pose_workspace_rig_state TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_pose_workspace_rig_state SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_identity_crop_artifact SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_identity_crop_artifact TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_identity_crop_artifact SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_comfy_workflow_receipt SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_comfy_workflow_receipt TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_comfy_workflow_receipt SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_comfy_output_registration_failure SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_comfy_output_registration_failure TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_comfy_output_registration_failure SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_pose_deferred_feature SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_pose_deferred_feature TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_pose_deferred_feature SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_comfy_workflow_spec SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_comfy_workflow_spec TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_comfy_workflow_spec SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_comfy_version_metadata SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_comfy_version_metadata TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_comfy_version_metadata SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_comfy_job SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_comfy_job TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_comfy_job SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_comfy_diagnostic_bundle SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_comfy_diagnostic_bundle TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_comfy_diagnostic_bundle SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_diagnostics_validation_matrix SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_diagnostics_validation_matrix TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_diagnostics_validation_matrix SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_diagnostics_error_taxonomy SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_diagnostics_error_taxonomy TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_diagnostics_error_taxonomy SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_diagnostics_prompt_response_matrix SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_diagnostics_prompt_response_matrix TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_diagnostics_prompt_response_matrix SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_command_log SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_command_log TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_command_log SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_diagnostics_session SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_diagnostics_session TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_diagnostics_session SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_model_config SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_model_config TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_model_config SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_model_apply SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_model_apply TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_model_apply SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_synthetic_input_guard SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_synthetic_input_guard TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_synthetic_input_guard SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_work_state_projection SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_work_state_projection TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_work_state_projection SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_dcc_panel_projection SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_dcc_panel_projection TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_dcc_panel_projection SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_screenshot_artifact_storage SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_screenshot_artifact_storage TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_screenshot_artifact_storage SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_spec_drift_finding SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_spec_drift_finding TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_spec_drift_finding SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_dcc_workflow_panel_projection SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_dcc_workflow_panel_projection TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_dcc_workflow_panel_projection SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_fr_workflow_event SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_fr_workflow_event TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_fr_workflow_event SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_model_manual_section SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_model_manual_section TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_model_manual_section SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_retrieval_policy SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_retrieval_policy TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_retrieval_policy SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_self_improve_sandbox_run SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_self_improve_sandbox_run TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_self_improve_sandbox_run SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_validator_first_pass_run SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_validator_first_pass_run TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_validator_first_pass_run SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_model_coordination_lease SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_model_coordination_lease TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_model_coordination_lease SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_model_manual_row_merge SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_model_manual_row_merge TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_model_manual_row_merge SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_model_manual_drift_guard SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_model_manual_drift_guard TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_model_manual_drift_guard SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE atelier_visual_steer_feedback SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create, update, delete WHERE fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_visual_steer_feedback TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_visual_steer_feedback SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_entities SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_entity_read(id) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND fn::mt120_loom_block_access(entity_key, record::id(workspace_id), 'read', 'fs.read')) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND type::record('loom_blocks', entity_key).content_type = 'view_def' AND type::record('loom_blocks', entity_key).workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND type::record('loom_blocks', entity_key).source_rich_document_id = type::record('knowledge_rich_documents', entity_key) AND type::record('knowledge_rich_documents', entity_key).workspace_id = workspace_id AND fn::mt120_document_access(entity_key, record::id(workspace_id), 'read', 'fs.read')) FOR create WHERE fn::mt120_entity_write(id, primary_source_id, workspace_id) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND fn::mt120_loom_block_access(entity_key, record::id(workspace_id), 'create', 'fs.write')) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND type::record('loom_blocks', entity_key).content_type = 'view_def' AND type::record('loom_blocks', entity_key).workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND type::record('loom_blocks', entity_key).source_rich_document_id = type::record('knowledge_rich_documents', entity_key) AND type::record('knowledge_rich_documents', entity_key).workspace_id = workspace_id AND fn::mt120_document_access(entity_key, record::id(workspace_id), 'update', 'fs.write')) FOR update WHERE fn::mt120_entity_write(id, primary_source_id, workspace_id) FOR delete WHERE entity_kind = 'loom_block' AND primary_source_id = NONE AND fn::mt154_stage_card_projection_delete(entity_key, record::id(workspace_id)) AND fn::mt154_stage_compensation(entity_key, record::id(workspace_id)).entity_id = record::id(id);\n", "DEFINE TABLE OVERWRITE knowledge_entities SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt120_entity_read(id) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND fn::mt120_loom_block_access(entity_key, record::id(workspace_id), 'read', 'fs.read')) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND type::record('loom_blocks', entity_key).content_type = 'view_def' AND type::record('loom_blocks', entity_key).workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')) FOR create WHERE fn::mt120_entity_write(id, primary_source_id, workspace_id) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND fn::mt120_loom_block_access(entity_key, record::id(workspace_id), 'create', 'fs.write')) OR (entity_kind = 'loom_block' AND primary_source_id = NONE AND type::record('loom_blocks', entity_key).content_type = 'view_def' AND type::record('loom_blocks', entity_key).workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')) FOR update WHERE fn::mt120_entity_write(id, primary_source_id, workspace_id) FOR delete NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_claims SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create, update, delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_claims SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_claim_spans SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(claim_id.workspace_id), 'read', 'fs.read') FOR create, update, delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_claim_spans SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_claim_conflicts SCHEMAFULL PERMISSIONS FOR select WHERE claim_id.workspace_id = conflicting_claim_id.workspace_id AND fn::mt109_has_workspace_access(record::id(claim_id.workspace_id), 'read', 'fs.read') FOR create, update, delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_claim_conflicts SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_memory_passages SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create, update, delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_memory_passages SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_passage_evidence SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(passage_id.workspace_id), 'read', 'fs.read') FOR create, update, delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_passage_evidence SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_rich_documents SCHEMAFULL\n    PERMISSIONS FOR select WHERE (deleted_at = NONE AND (fn::mt109_source_read('rich_document', rich_document_id, record::id(workspace_id), 'workspace', record::id(workspace_id)) OR fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'read', 'fs.read'))) OR (deleted_at != NONE AND fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write'))\n                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND deleted_at = NONE AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')\n                FOR update WHERE fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_document_delete(rich_document_id, record::id(workspace_id))\n                FOR delete WHERE fn::mt154_stage_card_projection_delete(rich_document_id, record::id(workspace_id));\n", "DEFINE TABLE OVERWRITE knowledge_rich_documents SCHEMAFULL\n    PERMISSIONS FOR select WHERE (deleted_at = NONE AND (fn::mt109_source_read('rich_document', rich_document_id, record::id(workspace_id), 'workspace', record::id(workspace_id)) OR fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'read', 'fs.read'))) OR (deleted_at != NONE AND fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'delete', 'fs.write'))\n                FOR create WHERE fn::mt109_live_session() AND created_in_session_id = $auth.id AND deleted_at = NONE AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')\n                FOR update WHERE fn::mt120_document_access(rich_document_id, record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_document_delete(rich_document_id, record::id(workspace_id))\n                FOR delete NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_context_bundles SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write') AND build_receipt_event_id != NONE AND build_receipt_event_id.authority_session_id = $auth.id AND build_receipt_event_id.wsids = [record::id(workspace_id)] FOR update, delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_context_bundles SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_context_bundle_items SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(bundle_id.workspace_id), 'read', 'fs.read') FOR create WHERE fn::mt109_has_workspace_access(record::id(bundle_id.workspace_id), 'create', 'fs.write') AND bundle_id.build_receipt_event_id.authority_session_id = $auth.id FOR update, delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_context_bundle_items SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_retrieval_traces SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write') AND (bundle_id = NONE OR bundle_id.workspace_id = workspace_id) AND (trace_receipt_event_id = NONE OR trace_receipt_event_id.authority_session_id = $auth.id) FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write') AND (trace_receipt_event_id = NONE OR (trace_receipt_event_id.authority_session_id = $auth.id AND trace_receipt_event_id.wsids = [record::id(workspace_id)])) FOR delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_retrieval_traces SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_crdt_denial_receipts SCHEMAFULL PERMISSIONS FOR select WHERE document_id != NONE AND fn::mt120_document_access(document_id, workspace_id, 'read', 'fs.read') FOR create WHERE document_id != NONE AND fn::mt120_document_access(document_id, workspace_id, 'update', 'fs.write') AND event_ledger_event_id.authority_session_id = $auth.id AND event_ledger_event_id.wsids = [workspace_id] FOR update, delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_crdt_denial_receipts SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_memory_ontology_terms SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create, update, delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_memory_ontology_terms SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_memory_ontology_aliases SCHEMAFULL PERMISSIONS FOR select WHERE term_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create, update, delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_memory_ontology_aliases SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_memory_facts SCHEMAFULL PERMISSIONS FOR select WHERE claim_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create, update, delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_memory_facts SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE knowledge_semantic_catalog_entries SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read') FOR create, update, delete NONE;\n", "DEFINE TABLE OVERWRITE knowledge_semantic_catalog_entries SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE loom_block_knowledge_bridge SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'read', 'fs.read') OR (block_id.content_type = 'view_def' AND block_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')) OR (block_id.source_rich_document_id != NONE AND record::id(block_id.source_rich_document_id) = record::id(block_id) AND block_id.workspace_id = workspace_id AND fn::mt120_document_access(record::id(block_id), record::id(workspace_id), 'read', 'fs.read'))\n                FOR create WHERE block_id.workspace_id = workspace_id AND entity_id.workspace_id = workspace_id AND entity_id.entity_kind = 'loom_block' AND entity_id.entity_key = record::id(block_id) AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'create', 'fs.write') OR (block_id.content_type = 'view_def' AND block_id.workspace_id = workspace_id AND entity_id.workspace_id = workspace_id AND entity_id.entity_kind = 'loom_block' AND entity_id.entity_key = record::id(block_id) AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')) OR (block_id.source_rich_document_id != NONE AND record::id(block_id.source_rich_document_id) = record::id(block_id) AND block_id.workspace_id = workspace_id AND entity_id.workspace_id = workspace_id AND entity_id.entity_kind = 'loom_block' AND entity_id.entity_key = record::id(block_id) AND fn::mt120_document_access(record::id(block_id), record::id(workspace_id), 'update', 'fs.write'))\n                FOR update NONE FOR delete WHERE block_id.source_rich_document_id != NONE AND record::id(block_id.source_rich_document_id) = record::id(block_id) AND fn::mt154_stage_card_projection_delete(record::id(block_id), record::id(workspace_id)) AND fn::mt154_stage_compensation(record::id(block_id), record::id(workspace_id)).entity_id = record::id(entity_id);\n", "DEFINE TABLE OVERWRITE loom_block_knowledge_bridge SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'read', 'fs.read') OR (block_id.content_type = 'view_def' AND block_id.workspace_id = workspace_id AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read'))\n                FOR create WHERE block_id.workspace_id = workspace_id AND entity_id.workspace_id = workspace_id AND entity_id.entity_kind = 'loom_block' AND entity_id.entity_key = record::id(block_id) AND fn::mt120_loom_block_access(record::id(block_id), record::id(workspace_id), 'create', 'fs.write') OR (block_id.content_type = 'view_def' AND block_id.workspace_id = workspace_id AND entity_id.workspace_id = workspace_id AND entity_id.entity_kind = 'loom_block' AND entity_id.entity_key = record::id(block_id) AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write'))\n                FOR update NONE FOR delete NONE;\n"),
    ("DEFINE TABLE OVERWRITE storage_graph_anchors SCHEMAFULL PERMISSIONS FOR select WHERE (graph_kind = 'loom_folder_tree' AND anchor_key = 'loom_folder_tree|' + scope_key AND record::id(id) = anchor_key AND fn::mt109_has_workspace_access(scope_key, 'read', 'fs.read')) OR (graph_kind = 'work_packet_dependencies' AND scope_key != 'global' AND scope_key = fn::mt158_dependency_graph_scope() AND anchor_key = 'work_packet_dependencies|' + scope_key AND record::id(id) = anchor_key AND fn::mt154_account_row($auth.account_id, 'fs.read')) FOR create, update WHERE (graph_kind = 'loom_folder_tree' AND anchor_key = 'loom_folder_tree|' + scope_key AND record::id(id) = anchor_key AND fn::mt109_has_workspace_access(scope_key, 'update', 'fs.write')) OR (graph_kind = 'work_packet_dependencies' AND scope_key != 'global' AND scope_key = fn::mt158_dependency_graph_scope() AND anchor_key = 'work_packet_dependencies|' + scope_key AND record::id(id) = anchor_key AND fn::mt154_account_row($auth.account_id, 'fs.write')) FOR delete NONE;\n", "DEFINE TABLE OVERWRITE storage_graph_anchors SCHEMAFULL PERMISSIONS FOR select WHERE graph_kind = 'loom_folder_tree' AND anchor_key = 'loom_folder_tree|' + scope_key AND record::id(id) = anchor_key AND fn::mt109_has_workspace_access(scope_key, 'read', 'fs.read') FOR create, update WHERE graph_kind = 'loom_folder_tree' AND anchor_key = 'loom_folder_tree|' + scope_key AND record::id(id) = anchor_key AND fn::mt109_has_workspace_access(scope_key, 'update', 'fs.write') FOR delete NONE;\n"),
    ("-- MT-157 (Master Spec 02-system-architecture.md:2758/2773/2776, LM-RLS-002): record users read with the exact\n-- RichDocument read + fs.read grant; the replace-all PUT (DELETE + CREATE) needs update + fs.write; rows are never\n-- updated in place. Workspace/document deletes cascade through the REFERENCE fields below.\nDEFINE TABLE OVERWRITE knowledge_debug_breakpoints SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt120_document_access(record::id(rich_document_id), record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE fn::mt120_document_access(record::id(rich_document_id), record::id(workspace_id), 'update', 'fs.write')\n                FOR update NONE\n                FOR delete WHERE fn::mt120_document_access(record::id(rich_document_id), record::id(workspace_id), 'update', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));\n", "DEFINE TABLE OVERWRITE knowledge_debug_breakpoints SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE loom_canvas_placements SCHEMAFULL\n    PERMISSIONS FOR select WHERE (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'read', 'fs.read') OR fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write')) AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n                FOR create WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n                FOR update WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n                FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id)) OR (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read'))) AND fn::mt154_stage_placement_delete(placement_id, record::id(placed_block_id), record::id(workspace_id), stage_provenance_key));\n", "DEFINE TABLE OVERWRITE loom_canvas_placements SCHEMAFULL\n    PERMISSIONS FOR select WHERE (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'read', 'fs.read') OR fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write')) AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n                FOR create WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n                FOR update WHERE fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read')))\n                FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id)) OR (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read'))));\n"),
    ("-- MT-154: activity spans are workspace-scoped like the calendar rows they annotate.\nDEFINE TABLE OVERWRITE calendar_activity_spans SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')\n                FOR update WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write')\n                    OR fn::mt109_has_workspace_access(record::id(workspace_id), 'update', 'fs.write')\n                FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write')\n                    OR fn::mt120_workspace_delete(record::id(workspace_id));\n", "DEFINE TABLE OVERWRITE calendar_activity_spans SCHEMAFULL PERMISSIONS NONE;\n"),
    ("-- MT-154 AC-154-3 (Master Spec 02-system-architecture.md:2776, LM-RLS-001/002): workspace readers read,\n-- workspace members capture (the row's actor is the session principal), captures are immutable, and\n-- only a workspace deleter (or the owner's workspace delete) removes them.\nDEFINE TABLE OVERWRITE stage_capture_artifacts SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')\n                FOR create WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'fs.write') AND $auth != NONE AND actor_id = $auth.principal_id.actor_id\n                FOR update NONE\n                FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id)) OR fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write');\n", "DEFINE TABLE OVERWRITE stage_capture_artifacts SCHEMAFULL PERMISSIONS NONE;\n"),
    ("-- MT-154 (AC-154-4, D-154-3): account-owned link; creating it additionally requires read on the exact\n-- target block (its loom_block resource or the same-id rich_document resource) so no account can pin\n-- another account's block. Delete stays with the workspace owner (workspace delete) or the link owner.\nDEFINE TABLE OVERWRITE atelier_intake_item_loom_projection SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_account_row(owner_account_id, 'fs.read') FOR create WHERE fn::mt154_account_row(owner_account_id, 'fs.write') AND (fn::mt120_loom_block_access(record::id(loom_block_id), record::id(workspace_id), 'read', 'fs.read') OR fn::mt120_document_access(record::id(loom_block_id), record::id(workspace_id), 'read', 'fs.read')) FOR update NONE FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write') OR fn::mt154_account_row(owner_account_id, 'fs.write');\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE atelier_intake_item_loom_projection TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE atelier_intake_item_loom_projection SCHEMAFULL PERMISSIONS FOR select, create, update NONE FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write');\n"),
    ("DEFINE TABLE OVERWRITE fems_workspace_write_anchors SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(workspace_key, 'read', 'memory.read') OR fn::mt109_has_workspace_access(workspace_key, 'create', 'memory.propose') OR fn::mt109_has_workspace_access(workspace_key, 'update', 'memory.review') OR fn::mt109_has_workspace_access(workspace_key, 'update', 'memory.commit')\n                FOR create WHERE fn::mt109_has_workspace_access(workspace_key, 'create', 'memory.propose') OR fn::mt109_has_workspace_access(workspace_key, 'create', 'memory.commit') OR fn::mt109_has_workspace_access(workspace_key, 'delete', 'fs.write')\n                FOR update WHERE fn::mt109_has_workspace_access(workspace_key, 'update', 'memory.review') OR fn::mt109_has_workspace_access(workspace_key, 'update', 'memory.commit') OR fn::mt109_has_workspace_access(workspace_key, 'delete', 'fs.write')\n                FOR delete WHERE fn::mt120_workspace_delete(workspace_key);\n", "DEFINE TABLE OVERWRITE fems_workspace_write_anchors SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(workspace_key, 'read', 'memory.read') OR fn::mt109_has_workspace_access(workspace_key, 'create', 'memory.propose') OR fn::mt109_has_workspace_access(workspace_key, 'update', 'memory.review') OR fn::mt109_has_workspace_access(workspace_key, 'update', 'memory.commit')\n                FOR create WHERE fn::mt109_has_workspace_access(workspace_key, 'create', 'memory.propose') OR fn::mt109_has_workspace_access(workspace_key, 'create', 'memory.commit')\n                FOR update WHERE fn::mt109_has_workspace_access(workspace_key, 'update', 'memory.review') OR fn::mt109_has_workspace_access(workspace_key, 'update', 'memory.commit')\n                FOR delete NONE;\n"),
    ("-- MT-154: the outbox row is bound to its workspace (string id) like the calendar mutation it records.\nDEFINE TABLE OVERWRITE calendar_mutation_outbox SCHEMAFULL\n    PERMISSIONS FOR select WHERE fn::mt109_has_workspace_access(workspace_id, 'read', 'fs.read')\n                FOR create WHERE fn::mt109_has_workspace_access(workspace_id, 'create', 'fs.write')\n                    OR fn::mt109_has_workspace_access(workspace_id, 'update', 'fs.write')\n                FOR update WHERE fn::mt109_has_workspace_access(workspace_id, 'update', 'fs.write')\n                FOR delete WHERE fn::mt109_has_workspace_access(workspace_id, 'delete', 'fs.write')\n                    OR fn::mt120_workspace_delete(workspace_id);\n", "DEFINE TABLE OVERWRITE calendar_mutation_outbox SCHEMAFULL PERMISSIONS NONE;\n"),
    ("-- MT-154 (AC-154-3, D-154-3): workspace-scope rows follow the workspace grant; global/surface rows are\n-- account-owned (owner_account_id stamped from $auth at create, never rewritten).\nDEFINE TABLE OVERWRITE preference_records SCHEMAFULL\n    PERMISSIONS FOR select WHERE (scope_kind = 'workspace' AND fn::mt109_has_workspace_access(scope_ref, 'read', 'fs.read'))\n                    OR (scope_kind != 'workspace' AND fn::mt154_account_row(owner_account_id, 'fs.read'))\n                FOR create, update WHERE (scope_kind = 'workspace' AND fn::mt109_has_workspace_access(scope_ref, 'update', 'fs.write'))\n                    OR (scope_kind != 'workspace' AND fn::mt154_account_row(owner_account_id, 'fs.write'))\n                FOR delete WHERE (scope_kind = 'workspace' AND fn::mt109_has_workspace_access(scope_ref, 'delete', 'fs.write'))\n                    OR (scope_kind != 'workspace' AND fn::mt154_account_row(owner_account_id, 'fs.write'));\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE preference_records TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE preference_records SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE TABLE OVERWRITE preference_change_receipts SCHEMAFULL\n    PERMISSIONS FOR select WHERE (scope_kind = 'workspace' AND fn::mt109_has_workspace_access(scope_ref, 'read', 'fs.read'))\n                    OR (scope_kind != 'workspace' AND fn::mt154_account_row(owner_account_id, 'fs.read'))\n                FOR create WHERE (scope_kind = 'workspace' AND fn::mt109_has_workspace_access(scope_ref, 'update', 'fs.write'))\n                    OR (scope_kind != 'workspace' AND fn::mt154_account_row(owner_account_id, 'fs.write'))\n                FOR update NONE\n                FOR delete WHERE (scope_kind = 'workspace' AND fn::mt109_has_workspace_access(scope_ref, 'delete', 'fs.write'))\n                    OR (scope_kind != 'workspace' AND fn::mt154_account_row(owner_account_id, 'fs.write'));\nDEFINE FIELD OVERWRITE owner_account_id ON TABLE preference_change_receipts TYPE option<record<local_accounts>> DEFAULT $auth.account_id READONLY;\n", "DEFINE TABLE OVERWRITE preference_change_receipts SCHEMAFULL PERMISSIONS NONE;\n"),
    ("DEFINE FUNCTION OVERWRITE fn::mt109_ledger_receipt($capability: option<string>, $event_type: string, $source: string, $aggregate: string, $payload: object, $wsids: array<string>) {\n    RETURN array::len($wsids) = 1 AND (\n        ($capability = 'fr.ingest.native_editor' AND $aggregate = 'native_editor_event'\n            AND $source = 'native_editor_fr_ingestion' AND $payload.envelope.workspace_id = $wsids[0]\n            AND (($payload.receipt_kind = 'native_editor_flight_recorder_pending' AND $event_type = 'FLIGHT_RECORDER_MIRROR_PENDING')\n                 OR ($payload.receipt_kind = 'native_editor_flight_recorder_recorded' AND $event_type = 'FLIGHT_RECORDER_MIRROR_RECORDED')))\n        OR ($capability = 'fr.ingest.runtime_chat' AND $aggregate = 'runtime_chat_event'\n            AND $source = 'runtime_chat_fr_ingestion' AND $payload.workspace_id = $wsids[0]\n            AND $payload.receipt_kind = 'runtime_chat_flight_recorder_recorded' AND $event_type = 'FLIGHT_RECORDER_MIRROR_RECORDED')\n        OR ($payload.workspace_id = $wsids[0] AND (\n            ($capability = 'memory.propose' AND $payload.receipt_kind = 'fems_memory_write_proposal'\n                AND $aggregate = 'fems_memory_proposal' AND $source = 'fems_memory_proposal_intake' AND $event_type = 'ARTIFACT_PROPOSED')\n            OR ($capability = 'memory.review' AND $payload.receipt_kind = 'fems_memory_write_review'\n                AND $aggregate = 'fems_memory_proposal' AND $source = 'fems_memory_proposal_review' AND $event_type IN ['PROMOTION_ACCEPTED', 'PROMOTION_REJECTED'])\n            OR ($capability = 'memory.commit' AND $payload.receipt_kind = 'fems_memory_write_committed'\n                AND $aggregate = 'fems_memory_commit' AND $source = 'fems_memory_proposal_commit' AND $event_type = 'ARTIFACT_STORED'))));\n};\n", "DEFINE FUNCTION OVERWRITE fn::mt109_ledger_receipt($capability: option<string>, $event_type: string, $source: string, $aggregate: string, $payload: object, $wsids: array<string>) {\n    RETURN array::len($wsids) = 1 AND (\n        ($capability = 'fr.ingest.native_editor' AND $aggregate = 'native_editor_event'\n            AND $source = 'native_editor_fr_ingestion' AND $payload.envelope.workspace_id = $wsids[0]\n            AND (($payload.receipt_kind = 'native_editor_flight_recorder_pending' AND $event_type = 'FLIGHT_RECORDER_MIRROR_PENDING')\n                 OR ($payload.receipt_kind = 'native_editor_flight_recorder_recorded' AND $event_type = 'FLIGHT_RECORDER_MIRROR_RECORDED')))\n        OR ($payload.workspace_id = $wsids[0] AND (\n            ($capability = 'memory.propose' AND $payload.receipt_kind = 'fems_memory_write_proposal'\n                AND $aggregate = 'fems_memory_proposal' AND $source = 'fems_memory_proposal_intake' AND $event_type = 'ARTIFACT_PROPOSED')\n            OR ($capability = 'memory.review' AND $payload.receipt_kind = 'fems_memory_write_review'\n                AND $aggregate = 'fems_memory_proposal' AND $source = 'fems_memory_proposal_review' AND $event_type IN ['PROMOTION_ACCEPTED', 'PROMOTION_REJECTED'])\n            OR ($capability = 'memory.commit' AND $payload.receipt_kind = 'fems_memory_write_committed'\n                AND $aggregate = 'fems_memory_commit' AND $source = 'fems_memory_proposal_commit' AND $event_type = 'ARTIFACT_STORED'))));\n};\n"),
    ("DEFINE FUNCTION OVERWRITE fn::mt109_ledger_producer($resource: option<record<protected_resources>>, $session: option<record<authenticated_sessions>>, $capability: option<string>, $action: option<string>, $wsids: array<string>) {\n    RETURN fn::mt109_ledger_workspace($resource, $wsids)\n        AND fn::mt109_ledger_access($resource, $session, $capability, $action)\n        AND (($resource.resource_kind = 'flight_recorder' AND $action = 'create' AND $capability IN ['fr.ingest.native_editor', 'fr.ingest.runtime_chat'])\n             OR ($resource.resource_kind = 'memory_proposal' AND (($action = 'create' AND $capability = 'memory.propose') OR ($action = 'update' AND $capability IN ['memory.review', 'memory.commit'])))\n             OR ($resource.resource_kind = 'reconciliation_queue' AND $action = 'reconcile' AND $capability IN ['fr.ingest.native_editor', 'memory.commit']));\n};\n", "DEFINE FUNCTION OVERWRITE fn::mt109_ledger_producer($resource: option<record<protected_resources>>, $session: option<record<authenticated_sessions>>, $capability: option<string>, $action: option<string>, $wsids: array<string>) {\n    RETURN fn::mt109_ledger_workspace($resource, $wsids)\n        AND fn::mt109_ledger_access($resource, $session, $capability, $action)\n        AND (($resource.resource_kind = 'flight_recorder' AND $action = 'create' AND $capability = 'fr.ingest.native_editor')\n             OR ($resource.resource_kind = 'memory_proposal' AND (($action = 'create' AND $capability = 'memory.propose') OR ($action = 'update' AND $capability IN ['memory.review', 'memory.commit'])))\n             OR ($resource.resource_kind = 'reconciliation_queue' AND $action = 'reconcile' AND $capability IN ['fr.ingest.native_editor', 'memory.commit']));\n};\n"),
    ("DEFINE FUNCTION OVERWRITE fn::mt109_ledger_reader($resource: option<record<protected_resources>>, $session: option<record<authenticated_sessions>>, $capability: option<string>, $action: option<string>, $wsids: array<string>) {\n    RETURN (fn::mt109_ledger_workspace($resource, $wsids)\n            AND (fn::mt109_ledger_producer($resource, $session, $capability, $action, $wsids)\n                 OR ($resource.resource_kind IN ['flight_recorder', 'reconciliation_queue'] AND $capability = 'fr.ingest.native_editor'\n                     AND fn::mt109_has_grant('flight_recorder', $wsids[0], 'read', 'fr.read'))\n                 OR ($resource.resource_kind = 'flight_recorder' AND $capability = 'fr.ingest.runtime_chat'\n                     AND fn::mt109_has_grant('flight_recorder', $wsids[0], 'read', 'fr.read'))\n                 OR ($resource.resource_kind IN ['memory_proposal', 'reconciliation_queue'] AND $capability IN ['memory.propose', 'memory.review', 'memory.commit']\n                     AND fn::mt109_has_grant('memory_proposal', $wsids[0], 'read', 'memory.read'))))\n        OR (fn::mt109_live_session() AND $resource != NONE AND array::len($wsids) = 1\n            AND $resource.lifecycle_state = 'active'\n            AND $resource.created_by_principal_id.status = 'enabled'\n            AND (($resource.resource_kind = 'flight_recorder' AND $resource.external_resource_id = $wsids[0]\n                  AND $capability = 'fr.ingest.native_editor'\n                  AND fn::mt109_has_grant('reconciliation_queue', 'mt109-protected-reconciliation:' + $wsids[0], 'reconcile', 'fr.ingest.native_editor'))\n                 OR ($resource.resource_kind = 'memory_proposal' AND $resource.external_resource_id = $wsids[0]\n                     AND $capability IN ['memory.propose', 'memory.review', 'memory.commit']\n                     AND fn::mt109_has_grant('reconciliation_queue', 'mt109-protected-reconciliation:' + $wsids[0], 'reconcile', 'memory.commit'))\n                 OR ($resource.resource_kind = 'reconciliation_queue'\n                     AND $resource.external_resource_id = 'mt109-protected-reconciliation:' + $wsids[0]\n                     AND (($capability = 'fr.ingest.native_editor'\n                           AND fn::mt109_has_grant('reconciliation_queue', 'mt109-protected-reconciliation:' + $wsids[0], 'reconcile', 'fr.ingest.native_editor'))\n                          OR ($capability IN ['memory.propose', 'memory.review', 'memory.commit']\n                              AND fn::mt109_has_grant('reconciliation_queue', 'mt109-protected-reconciliation:' + $wsids[0], 'reconcile', 'memory.commit'))))));\n};\n", "DEFINE FUNCTION OVERWRITE fn::mt109_ledger_reader($resource: option<record<protected_resources>>, $session: option<record<authenticated_sessions>>, $capability: option<string>, $action: option<string>, $wsids: array<string>) {\n    RETURN (fn::mt109_ledger_workspace($resource, $wsids)\n            AND (fn::mt109_ledger_producer($resource, $session, $capability, $action, $wsids)\n                 OR ($resource.resource_kind IN ['flight_recorder', 'reconciliation_queue'] AND $capability = 'fr.ingest.native_editor'\n                     AND fn::mt109_has_grant('flight_recorder', $wsids[0], 'read', 'fr.read'))\n                 OR ($resource.resource_kind IN ['memory_proposal', 'reconciliation_queue'] AND $capability IN ['memory.propose', 'memory.review', 'memory.commit']\n                     AND fn::mt109_has_grant('memory_proposal', $wsids[0], 'read', 'memory.read'))))\n        OR (fn::mt109_live_session() AND $resource != NONE AND array::len($wsids) = 1\n            AND $resource.lifecycle_state = 'active'\n            AND $resource.created_by_principal_id.status = 'enabled'\n            AND (($resource.resource_kind = 'flight_recorder' AND $resource.external_resource_id = $wsids[0]\n                  AND $capability = 'fr.ingest.native_editor'\n                  AND fn::mt109_has_grant('reconciliation_queue', 'mt109-protected-reconciliation:' + $wsids[0], 'reconcile', 'fr.ingest.native_editor'))\n                 OR ($resource.resource_kind = 'memory_proposal' AND $resource.external_resource_id = $wsids[0]\n                     AND $capability IN ['memory.propose', 'memory.review', 'memory.commit']\n                     AND fn::mt109_has_grant('reconciliation_queue', 'mt109-protected-reconciliation:' + $wsids[0], 'reconcile', 'memory.commit'))\n                 OR ($resource.resource_kind = 'reconciliation_queue'\n                     AND $resource.external_resource_id = 'mt109-protected-reconciliation:' + $wsids[0]\n                     AND (($capability = 'fr.ingest.native_editor'\n                           AND fn::mt109_has_grant('reconciliation_queue', 'mt109-protected-reconciliation:' + $wsids[0], 'reconcile', 'fr.ingest.native_editor'))\n                          OR ($capability IN ['memory.propose', 'memory.review', 'memory.commit']\n                              AND fn::mt109_has_grant('reconciliation_queue', 'mt109-protected-reconciliation:' + $wsids[0], 'reconcile', 'memory.commit'))))));\n};\n"),
    ("-- Legacy generic sources have no account-bound resource kind in this producer; never delete them by workspace membership alone.\nIF array::len(SELECT id FROM documents WHERE workspace_id = $workspace) > 0 {\n    RETURN false;\n};\n-- MT-153/MT-154/MT-157 (Operator decision 2026-09-22 extended as C2 did): rows of the account-scoped Loom,\n-- calendar, Stage, Canvas and breakpoint surfaces can only be created by holders of this workspace's grants,\n-- so the owner's delete removes them through their workspace REFERENCE ON DELETE CASCADE.\nIF array::len(SELECT id FROM atelier_intake_item_loom_projection WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM ai_bronze_records WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM ai_silver_records WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM blocks WHERE document_id IN (SELECT VALUE id FROM documents WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM documents WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claim_conflicts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claim_spans WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claims WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_code_scip_imports WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_context_bundle_items WHERE bundle_id IN (SELECT VALUE id FROM knowledge_context_bundles WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_context_bundles WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_bridge_decisions WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_detection_findings WHERE job_id IN (SELECT VALUE id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_resolution_jobs WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_facts WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_ontology_aliases WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_ontology_terms WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_passages WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_passage_evidence WHERE passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_retrieval_traces WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_semantic_catalog_entries WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_boards WHERE (workspace_id = $workspace OR block_id.workspace_id = $workspace) AND (workspace_id = $workspace AND block_id.workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_placements WHERE (workspace_id = $workspace OR canvas_block_id.workspace_id = $workspace OR placed_block_id.workspace_id = $workspace) AND (workspace_id = $workspace AND canvas_block_id.workspace_id = $workspace AND placed_block_id.workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_visual_edges WHERE (workspace_id = $workspace OR canvas_block_id.workspace_id = $workspace OR from_placement_id.workspace_id = $workspace OR to_placement_id.workspace_id = $workspace) AND (workspace_id = $workspace AND canvas_block_id.workspace_id = $workspace AND from_placement_id.workspace_id = $workspace AND to_placement_id.workspace_id = $workspace AND from_placement_id.canvas_block_id = canvas_block_id AND to_placement_id.canvas_block_id = canvas_block_id) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM documents WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM blocks WHERE document_id IN (SELECT VALUE id FROM documents WHERE workspace_id = $workspace) AND (document_id IN (SELECT VALUE id FROM documents WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvases WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvas_nodes WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace) AND (canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvas_edges WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace) AND (canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvas_edges WHERE from_node_id IN (SELECT VALUE id FROM canvas_nodes WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) AND (canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvas_edges WHERE to_node_id IN (SELECT VALUE id FROM canvas_nodes WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) AND (canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM ai_bronze_records WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM ai_silver_records WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM ai_silver_records WHERE bronze_ref IN (SELECT VALUE id FROM ai_bronze_records WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM assets WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_blocks WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_edges WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_edges WHERE source_block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_edges WHERE target_block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM calendar_sources WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM calendar_events WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM calendar_events WHERE source_id IN (SELECT VALUE id FROM calendar_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_source_roots WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_sources WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_sources WHERE root_id IN (SELECT VALUE id FROM knowledge_source_roots WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_sources WHERE asset_id IN (SELECT VALUE id FROM assets WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_sources WHERE loom_block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_sources WHERE document_id IN (SELECT VALUE id FROM documents WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_index_runs WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_spans WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_entities WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_entity_spans WHERE entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_edges WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_edges WHERE source_entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_edges WHERE target_entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_edge_spans WHERE edge_id IN (SELECT VALUE id FROM knowledge_edges WHERE workspace_id = $workspace) AND (edge_id IN (SELECT VALUE id FROM knowledge_edges WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claims WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claim_spans WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claim_conflicts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claim_conflicts WHERE conflicting_claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_passages WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_passage_evidence WHERE passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace) AND (passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_passage_evidence WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_passage_evidence WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_wiki_projections WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_rich_documents WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_rich_document_title_anchors WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_rich_document_versions WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_editor_code_nodes WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_context_bundles WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_context_bundle_items WHERE bundle_id IN (SELECT VALUE id FROM knowledge_context_bundles WHERE workspace_id = $workspace) AND (bundle_id IN (SELECT VALUE id FROM knowledge_context_bundles WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_retrieval_traces WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_idempotency_keys WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_root_policies WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_policy_decisions WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_receipts WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_receipts WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_spans WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_spans WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_spans WHERE receipt_id IN (SELECT VALUE id FROM knowledge_ingestion_receipts WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_repair_queue WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_repair_queue WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_code_files WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_code_files WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_code_scip_imports WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_code_repair_queue WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_code_repair_queue WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_ontology_terms WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_ontology_aliases WHERE term_id IN (SELECT VALUE id FROM knowledge_memory_ontology_terms WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_ontology_aliases WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_facts WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_facts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_facts WHERE subject_entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_facts WHERE object_entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_detection_findings WHERE job_id IN (SELECT VALUE id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace) AND (job_id IN (SELECT VALUE id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_detection_findings WHERE conflict_id IN (SELECT VALUE id FROM knowledge_claim_conflicts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) AND (job_id IN (SELECT VALUE id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_resolution_jobs WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_resolution_jobs WHERE conflict_id IN (SELECT VALUE id FROM knowledge_claim_conflicts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_bridge_decisions WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_bridge_decisions WHERE entity_id_a IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_bridge_decisions WHERE entity_id_b IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_semantic_catalog_entries WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_document_embeds WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_document_backlinks WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_document_backlinks WHERE source_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_folders WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_folders WHERE parent_folder_id IN (SELECT VALUE id FROM loom_folders WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_folder_members WHERE folder_id IN (SELECT VALUE id FROM loom_folders WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_folder_members WHERE block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_folder_members WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_wiki_overlays WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_quick_switcher_recents WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_workbench_layout_states WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_workspace_settings_states WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_rich_document_drafts WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_rich_document_drafts WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_workspace_search_bookmark_states WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_debug_breakpoints WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_debug_breakpoints WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM media_asset_tiers WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM media_asset_tiers WHERE asset_id IN (SELECT VALUE id FROM assets WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_collections WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_collection_members WHERE collection_id IN (SELECT VALUE id FROM loom_collections WHERE workspace_id = $workspace) AND (collection_id IN (SELECT VALUE id FROM loom_collections WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_collection_members WHERE asset_id IN (SELECT VALUE id FROM assets WHERE workspace_id = $workspace) AND (collection_id IN (SELECT VALUE id FROM loom_collections WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_ai_suggestions WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_boards WHERE block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_boards WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_placements WHERE canvas_block_id IN (SELECT VALUE id FROM loom_canvas_boards WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_placements WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_visual_edges WHERE canvas_block_id IN (SELECT VALUE id FROM loom_canvas_boards WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_visual_edges WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_visual_edges WHERE from_placement_id IN (SELECT VALUE id FROM loom_canvas_placements WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_visual_edges WHERE to_placement_id IN (SELECT VALUE id FROM loom_canvas_placements WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_search_index WHERE block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_search_index WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM calendar_activity_spans WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM stage_capture_artifacts WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_packs WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_proposals WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_items WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_commit_reports WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_commit_reports WHERE proposal_id IN (SELECT VALUE id FROM fems_memory_proposals WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_commit_fr_outbox WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_commit_fr_outbox WHERE proposal_id IN (SELECT VALUE id FROM fems_memory_proposals WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_commit_fr_outbox WHERE commit_id IN (SELECT VALUE id FROM fems_memory_commit_reports WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_lifecycle_fr_outbox WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_lifecycle_fr_outbox WHERE proposal_id IN (SELECT VALUE id FROM fems_memory_proposals WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_view_fr_outbox WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nFOR $source IN (SELECT id FROM knowledge_sources WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'knowledge_source' AND external_resource_id = record::id($source.id) AND lifecycle_state = 'active') != 1 { RETURN false; }; };\nFOR $source IN (SELECT id FROM knowledge_code_files WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'knowledge_code_file' AND external_resource_id = record::id($source.id) AND lifecycle_state = 'active') != 1 { RETURN false; }; };\nFOR $source IN (SELECT id FROM fems_memory_packs WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'memory_pack' AND external_resource_id = $external AND lifecycle_state = 'active') != 1 { RETURN false; }; };\nFOR $source IN (SELECT id FROM fems_memory_proposals WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'memory_proposal' AND external_resource_id = $external AND lifecycle_state = 'active') != 1 { RETURN false; }; };\nFOR $source IN (SELECT id FROM fems_memory_items WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'memory_item' AND external_resource_id = $external AND lifecycle_state = 'active') != 1 { RETURN false; }; };\nFOR $source IN (SELECT id FROM fems_memory_commit_reports WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'memory_commit_report' AND external_resource_id = $external AND lifecycle_state = 'active') != 1 { RETURN false; }; };\n    FOR $row IN (SELECT created_in_session_id FROM knowledge_source_roots WHERE workspace_id = $workspace) { IF $row.created_in_session_id = NONE OR $row.created_in_session_id.account_id != $account OR $row.created_in_session_id.access_space_id != $space { RETURN false; }; };\n    FOR $row IN (SELECT created_in_session_id FROM knowledge_index_runs WHERE workspace_id = $workspace) { IF $row.created_in_session_id = NONE OR $row.created_in_session_id.account_id != $account OR $row.created_in_session_id.access_space_id != $space { RETURN false; }; };\n    FOR $run IN (SELECT scope FROM knowledge_index_runs WHERE workspace_id = $workspace) {\n        IF $run.scope.source_ids = NONE { RETURN false; };\n        FOR $key IN $run.scope.source_ids {\n            IF type::record('knowledge_sources', $key).workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', $key, 'delete', 'fs.write') { RETURN false; };\n        };\n    };\n    FOR $entity IN (SELECT * FROM knowledge_entities WHERE workspace_id = $workspace) {\n        IF $entity.entity_kind = 'loom_block' AND $entity.primary_source_id = NONE {\n            IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind IN ['loom_block','rich_document'] AND external_resource_id = $entity.entity_key AND lifecycle_state = 'active') != 1 { RETURN false; };\n        } ELSE IF $entity.primary_source_id = NONE OR $entity.primary_source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($entity.primary_source_id), 'delete', 'fs.write') { RETURN false; };\n        FOR $link IN (SELECT span_id FROM knowledge_entity_spans WHERE entity_id = $entity.id) {\n            IF $link.span_id.source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($link.span_id.source_id), 'delete', 'fs.write') { RETURN false; };\n        };\n    };\n    FOR $edge IN (SELECT * FROM knowledge_edges WHERE workspace_id = $workspace) {\n        IF $edge.source_entity_id.workspace_id != $workspace OR $edge.target_entity_id.workspace_id != $workspace { RETURN false; };\n        FOR $link IN (SELECT span_id FROM knowledge_edge_spans WHERE edge_id = $edge.id) {\n            IF $link.span_id.source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($link.span_id.source_id), 'delete', 'fs.write') { RETURN false; };\n        };\n    };\n    IF array::len(SELECT id FROM knowledge_ingestion_receipts WHERE workspace_id = $workspace AND (source_id.workspace_id = $workspace) != true) > 0\n        OR array::len(SELECT id FROM knowledge_ingestion_spans WHERE workspace_id = $workspace AND (source_id.workspace_id = $workspace AND receipt_id.workspace_id = $workspace AND receipt_id.source_id = source_id) != true) > 0\n        OR array::len(SELECT id FROM knowledge_ingestion_repair_queue WHERE workspace_id = $workspace AND (source_id.workspace_id = $workspace) != true) > 0\n        OR array::len(SELECT id FROM knowledge_code_repair_queue WHERE workspace_id = $workspace AND (source_id.workspace_id = $workspace) != true) > 0 { RETURN false; };\n    RETURN true;\n};\n", "-- Legacy generic sources have no account-bound resource kind in this producer; never delete them by workspace membership alone.\nIF array::len(SELECT id FROM documents WHERE workspace_id = $workspace) > 0\n    OR array::len(SELECT id FROM assets WHERE workspace_id = $workspace) > 0\n    OR array::len(SELECT id FROM canvases WHERE workspace_id = $workspace) > 0 {\n    RETURN false;\n};\nIF array::len(SELECT id FROM atelier_intake_item_loom_projection WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM ai_bronze_records WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM ai_silver_records WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM assets WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM blocks WHERE document_id IN (SELECT VALUE id FROM documents WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM calendar_activity_spans WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM calendar_events WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM calendar_sources WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvas_edges WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvas_nodes WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvases WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM documents WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claim_conflicts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claim_spans WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claims WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_code_scip_imports WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_context_bundle_items WHERE bundle_id IN (SELECT VALUE id FROM knowledge_context_bundles WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_context_bundles WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_debug_breakpoints WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_bridge_decisions WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_detection_findings WHERE job_id IN (SELECT VALUE id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_resolution_jobs WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_facts WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_ontology_aliases WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_ontology_terms WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_passages WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_passage_evidence WHERE passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_quick_switcher_recents WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_retrieval_traces WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_semantic_catalog_entries WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_wiki_projections WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_ai_suggestions WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_boards WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_placements WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_visual_edges WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_collection_members WHERE collection_id IN (SELECT VALUE id FROM loom_collections WHERE workspace_id = $workspace)) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_collections WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_folder_members WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_folders WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_wiki_overlays WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM media_asset_tiers WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM stage_capture_artifacts WHERE workspace_id = $workspace) > 0 { RETURN false; };\nIF array::len(SELECT id FROM documents WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM blocks WHERE document_id IN (SELECT VALUE id FROM documents WHERE workspace_id = $workspace) AND (document_id IN (SELECT VALUE id FROM documents WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvases WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvas_nodes WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace) AND (canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvas_edges WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace) AND (canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvas_edges WHERE from_node_id IN (SELECT VALUE id FROM canvas_nodes WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) AND (canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM canvas_edges WHERE to_node_id IN (SELECT VALUE id FROM canvas_nodes WHERE canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) AND (canvas_id IN (SELECT VALUE id FROM canvases WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM ai_bronze_records WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM ai_silver_records WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM ai_silver_records WHERE bronze_ref IN (SELECT VALUE id FROM ai_bronze_records WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM assets WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_blocks WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_edges WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_edges WHERE source_block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_edges WHERE target_block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM calendar_sources WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM calendar_events WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM calendar_events WHERE source_id IN (SELECT VALUE id FROM calendar_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_source_roots WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_sources WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_sources WHERE root_id IN (SELECT VALUE id FROM knowledge_source_roots WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_sources WHERE asset_id IN (SELECT VALUE id FROM assets WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_sources WHERE loom_block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_sources WHERE document_id IN (SELECT VALUE id FROM documents WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_index_runs WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_spans WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_entities WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_entity_spans WHERE entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_edges WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_edges WHERE source_entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_edges WHERE target_entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_edge_spans WHERE edge_id IN (SELECT VALUE id FROM knowledge_edges WHERE workspace_id = $workspace) AND (edge_id IN (SELECT VALUE id FROM knowledge_edges WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claims WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claim_spans WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claim_conflicts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_claim_conflicts WHERE conflicting_claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_passages WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_passage_evidence WHERE passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace) AND (passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_passage_evidence WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_passage_evidence WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (passage_id IN (SELECT VALUE id FROM knowledge_memory_passages WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_wiki_projections WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_rich_documents WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_rich_document_title_anchors WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_rich_document_versions WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_editor_code_nodes WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_context_bundles WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_context_bundle_items WHERE bundle_id IN (SELECT VALUE id FROM knowledge_context_bundles WHERE workspace_id = $workspace) AND (bundle_id IN (SELECT VALUE id FROM knowledge_context_bundles WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_retrieval_traces WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_idempotency_keys WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_root_policies WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_policy_decisions WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_receipts WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_receipts WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_spans WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_spans WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_spans WHERE receipt_id IN (SELECT VALUE id FROM knowledge_ingestion_receipts WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_repair_queue WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_ingestion_repair_queue WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_code_files WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_code_files WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_code_scip_imports WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_code_repair_queue WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_code_repair_queue WHERE source_id IN (SELECT VALUE id FROM knowledge_sources WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_ontology_terms WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_ontology_aliases WHERE term_id IN (SELECT VALUE id FROM knowledge_memory_ontology_terms WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_ontology_aliases WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_facts WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_facts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_facts WHERE subject_entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_facts WHERE object_entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_detection_findings WHERE job_id IN (SELECT VALUE id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace) AND (job_id IN (SELECT VALUE id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_detection_findings WHERE conflict_id IN (SELECT VALUE id FROM knowledge_claim_conflicts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) AND (job_id IN (SELECT VALUE id FROM knowledge_memory_conflict_detection_jobs WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_resolution_jobs WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_conflict_resolution_jobs WHERE conflict_id IN (SELECT VALUE id FROM knowledge_claim_conflicts WHERE claim_id IN (SELECT VALUE id FROM knowledge_claims WHERE workspace_id = $workspace)) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_bridge_decisions WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_bridge_decisions WHERE entity_id_a IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_memory_bridge_decisions WHERE entity_id_b IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_semantic_catalog_entries WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_document_embeds WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_document_backlinks WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_document_backlinks WHERE source_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_knowledge_bridge WHERE entity_id IN (SELECT VALUE id FROM knowledge_entities WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_folders WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_folders WHERE parent_folder_id IN (SELECT VALUE id FROM loom_folders WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_folder_members WHERE folder_id IN (SELECT VALUE id FROM loom_folders WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_folder_members WHERE block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_folder_members WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_wiki_overlays WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_quick_switcher_recents WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_workbench_layout_states WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_workspace_settings_states WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_rich_document_drafts WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_rich_document_drafts WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_workspace_search_bookmark_states WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_debug_breakpoints WHERE rich_document_id IN (SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM knowledge_debug_breakpoints WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM media_asset_tiers WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM media_asset_tiers WHERE asset_id IN (SELECT VALUE id FROM assets WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_collections WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_collection_members WHERE collection_id IN (SELECT VALUE id FROM loom_collections WHERE workspace_id = $workspace) AND (collection_id IN (SELECT VALUE id FROM loom_collections WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_collection_members WHERE asset_id IN (SELECT VALUE id FROM assets WHERE workspace_id = $workspace) AND (collection_id IN (SELECT VALUE id FROM loom_collections WHERE workspace_id = $workspace)) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_ai_suggestions WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_boards WHERE block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_boards WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_placements WHERE canvas_block_id IN (SELECT VALUE id FROM loom_canvas_boards WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_placements WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_visual_edges WHERE canvas_block_id IN (SELECT VALUE id FROM loom_canvas_boards WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_visual_edges WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_visual_edges WHERE from_placement_id IN (SELECT VALUE id FROM loom_canvas_placements WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_canvas_visual_edges WHERE to_placement_id IN (SELECT VALUE id FROM loom_canvas_placements WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_search_index WHERE block_id IN (SELECT VALUE id FROM loom_blocks WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_search_index WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM calendar_activity_spans WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM stage_capture_artifacts WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_packs WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_proposals WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_items WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_commit_reports WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_commit_reports WHERE proposal_id IN (SELECT VALUE id FROM fems_memory_proposals WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_commit_fr_outbox WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_commit_fr_outbox WHERE proposal_id IN (SELECT VALUE id FROM fems_memory_proposals WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_commit_fr_outbox WHERE commit_id IN (SELECT VALUE id FROM fems_memory_commit_reports WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_lifecycle_fr_outbox WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM fems_memory_lifecycle_fr_outbox WHERE proposal_id IN (SELECT VALUE id FROM fems_memory_proposals WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nIF array::len(SELECT id FROM loom_block_view_fr_outbox WHERE workspace_id IN (SELECT VALUE id FROM workspaces WHERE id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };\nFOR $source IN (SELECT id FROM knowledge_sources WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'knowledge_source' AND external_resource_id = record::id($source.id) AND lifecycle_state = 'active') != 1 { RETURN false; }; };\nFOR $source IN (SELECT id FROM knowledge_code_files WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'knowledge_code_file' AND external_resource_id = record::id($source.id) AND lifecycle_state = 'active') != 1 { RETURN false; }; };\nFOR $source IN (SELECT id FROM fems_memory_packs WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'memory_pack' AND external_resource_id = $external AND lifecycle_state = 'active') != 1 { RETURN false; }; };\nFOR $source IN (SELECT id FROM fems_memory_proposals WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'memory_proposal' AND external_resource_id = $external AND lifecycle_state = 'active') != 1 { RETURN false; }; };\nFOR $source IN (SELECT id FROM fems_memory_items WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'memory_item' AND external_resource_id = $external AND lifecycle_state = 'active') != 1 { RETURN false; }; };\nFOR $source IN (SELECT id FROM fems_memory_commit_reports WHERE workspace_id = $workspace) { IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind = 'memory_commit_report' AND external_resource_id = $external AND lifecycle_state = 'active') != 1 { RETURN false; }; };\n    FOR $row IN (SELECT created_in_session_id FROM knowledge_source_roots WHERE workspace_id = $workspace) { IF $row.created_in_session_id = NONE OR $row.created_in_session_id.account_id != $account OR $row.created_in_session_id.access_space_id != $space { RETURN false; }; };\n    FOR $row IN (SELECT created_in_session_id FROM knowledge_index_runs WHERE workspace_id = $workspace) { IF $row.created_in_session_id = NONE OR $row.created_in_session_id.account_id != $account OR $row.created_in_session_id.access_space_id != $space { RETURN false; }; };\n    FOR $run IN (SELECT scope FROM knowledge_index_runs WHERE workspace_id = $workspace) {\n        IF $run.scope.source_ids = NONE { RETURN false; };\n        FOR $key IN $run.scope.source_ids {\n            IF type::record('knowledge_sources', $key).workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', $key, 'delete', 'fs.write') { RETURN false; };\n        };\n    };\n    FOR $entity IN (SELECT * FROM knowledge_entities WHERE workspace_id = $workspace) {\n        IF $entity.entity_kind = 'loom_block' AND $entity.primary_source_id = NONE {\n            IF array::len(SELECT id FROM protected_resources WHERE id IN $resources.id AND resource_kind IN ['loom_block','rich_document'] AND external_resource_id = $entity.entity_key AND lifecycle_state = 'active') != 1 { RETURN false; };\n        } ELSE IF $entity.primary_source_id = NONE OR $entity.primary_source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($entity.primary_source_id), 'delete', 'fs.write') { RETURN false; };\n        FOR $link IN (SELECT span_id FROM knowledge_entity_spans WHERE entity_id = $entity.id) {\n            IF $link.span_id.source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($link.span_id.source_id), 'delete', 'fs.write') { RETURN false; };\n        };\n    };\n    FOR $edge IN (SELECT * FROM knowledge_edges WHERE workspace_id = $workspace) {\n        IF $edge.source_entity_id.workspace_id != $workspace OR $edge.target_entity_id.workspace_id != $workspace { RETURN false; };\n        FOR $link IN (SELECT span_id FROM knowledge_edge_spans WHERE edge_id = $edge.id) {\n            IF $link.span_id.source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($link.span_id.source_id), 'delete', 'fs.write') { RETURN false; };\n        };\n    };\n    IF array::len(SELECT id FROM knowledge_ingestion_receipts WHERE workspace_id = $workspace AND (source_id.workspace_id = $workspace) != true) > 0\n        OR array::len(SELECT id FROM knowledge_ingestion_spans WHERE workspace_id = $workspace AND (source_id.workspace_id = $workspace AND receipt_id.workspace_id = $workspace AND receipt_id.source_id = source_id) != true) > 0\n        OR array::len(SELECT id FROM knowledge_ingestion_repair_queue WHERE workspace_id = $workspace AND (source_id.workspace_id = $workspace) != true) > 0\n        OR array::len(SELECT id FROM knowledge_code_repair_queue WHERE workspace_id = $workspace AND (source_id.workspace_id = $workspace) != true) > 0 { RETURN false; };\n    RETURN true;\n};\n"),
    ("DEFINE FUNCTION OVERWRITE fn::mt120_index_source_read($source: option<record<knowledge_sources>>, $workspace: record<workspaces>) {\n    RETURN $source != NONE AND $source.workspace_id = $workspace AND $source.source_kind IN ['file', 'rich_document']\n        AND fn::mt109_source_read('knowledge_source', record::id($source), record::id($workspace), 'workspace', record::id($workspace));\n};\n", "DEFINE FUNCTION OVERWRITE fn::mt120_index_source_read($source: option<record<knowledge_sources>>, $workspace: record<workspaces>) {\n    RETURN $source != NONE AND $source.workspace_id = $workspace AND $source.source_kind = 'file'\n        AND fn::mt109_source_read('knowledge_source', record::id($source), record::id($workspace), 'workspace', record::id($workspace));\n};\n"),
    ("DEFINE FUNCTION OVERWRITE fn::mt120_index_source_write($source: option<record<knowledge_sources>>, $workspace: record<workspaces>) {\n    RETURN $source != NONE AND $source.workspace_id = $workspace AND $source.source_kind IN ['file', 'rich_document']\n        AND fn::mt109_has_grant('knowledge_source', record::id($source), 'update', 'memory.propose')\n        AND fn::mt109_has_workspace_access(record::id($workspace), 'read', 'memory.read');\n};\n", "DEFINE FUNCTION OVERWRITE fn::mt120_index_source_write($source: option<record<knowledge_sources>>, $workspace: record<workspaces>) {\n    RETURN $source != NONE AND $source.workspace_id = $workspace AND $source.source_kind = 'file'\n        AND fn::mt109_has_grant('knowledge_source', record::id($source), 'update', 'memory.propose')\n        AND fn::mt109_has_workspace_access(record::id($workspace), 'read', 'memory.read');\n};\n"),
];
/// End (exclusive, just past the terminating `;`) of the top-level SurrealQL statement starting
/// at `start`: quoted text and `--` comments are skipped and `{}` nesting is tracked.
fn surql_statement_end(source: &str, start: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut depth = 0_i64;
    let mut quote: Option<u8> = None;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(delimiter) = quote {
            if byte == b'\\' {
                index += 2;
                continue;
            }
            if byte == delimiter {
                quote = None;
            }
        } else {
            match byte {
                b'\'' | b'"' => quote = Some(byte),
                b'-' if bytes.get(index + 1) == Some(&b'-') => {
                    index += source[index..].find('\n')?;
                }
                b'{' => depth += 1,
                b'}' => depth -= 1,
                b';' if depth == 0 => return Some(index + 1),
                _ => {}
            }
        }
        index += 1;
    }
    None
}

/// Offset of `line` in `source`: its unique full-line occurrence or, when it never fills a whole
/// line, its unique substring occurrence.
fn unique_line_offset(source: &str, line: &str) -> Option<usize> {
    let bytes = source.as_bytes();
    let (mut full, mut full_count, mut partial, mut partial_count) = (0, 0_usize, 0, 0_usize);
    for (offset, _) in source.match_indices(line) {
        partial = offset;
        partial_count += 1;
        let after = offset + line.len();
        if (offset == 0 || bytes[offset - 1] == b'\n')
            && (after == bytes.len() || bytes[after] == b'\n')
        {
            full = offset;
            full_count += 1;
        }
    }
    match (full_count, partial_count) {
        (1, _) => Some(full),
        (0, 1) => Some(partial),
        _ => None,
    }
}

/// Adds to `spans` (start -> end in [`SCHEMA`]) the complete `DEFINE ... OVERWRITE` statement
/// enclosing each uniquely located line of `delta`; returns how many lines were located.
fn schema_statements_enclosing(delta: &str, spans: &mut BTreeMap<usize, usize>) -> usize {
    let mut located = 0;
    for line in delta.split('\n') {
        if line.trim().len() < 8 {
            continue;
        }
        let Some(offset) = unique_line_offset(SCHEMA, line) else {
            continue;
        };
        let Some(head) = SCHEMA[..offset + line.len()].rfind("\nDEFINE ") else {
            continue;
        };
        let start = head + 1;
        let Some(end) = surql_statement_end(SCHEMA, start) else {
            continue;
        };
        let first_line = SCHEMA[start..].split('\n').next().unwrap_or_default();
        if end <= offset || !first_line.contains(" OVERWRITE ") {
            continue;
        }
        spans.insert(start, end);
        located += 1;
    }
    located
}

/// Every statement changed by the revision-160 deltas (MT-154, MT-109 C3/C2, standalone Loom update,
/// MT-109 C1), re-emitted verbatim from [`SCHEMA`] so an upgraded store reaches the exact current
/// catalog: the MT-154 authority block first, then the complete enclosing `DEFINE ... OVERWRITE`
/// statement of every delta pair, deduplicated, in schema order. A new `MT154_SCHEMA_DELTAS` pair is
/// re-emitted with no further code. Pairs whose text a later delta rewrote are covered by that later
/// pair. Only OVERWRITE definitions are emitted (no data statements).
fn schema_delta_upgrade_statements() -> String {
    let mut statements = String::new();
    let mut block = None;
    if let Some(begin) = SCHEMA.find(MT154_AUTHORITY_BLOCK_BEGIN) {
        let start = begin + 1;
        let end = SCHEMA[begin..]
            .find(MT154_AUTHORITY_BLOCK_END)
            .map(|offset| begin + offset + MT154_AUTHORITY_BLOCK_END.len())
            .expect("MT-154 authority block must terminate");
        statements.push_str(&SCHEMA[start..end]);
        block = Some(start..end);
    }
    let mut spans = BTreeMap::new();
    for deltas in [
        MT154_SCHEMA_DELTAS,
        &MT109_C3_SCHEMA_DELTAS[..],
        &MT109_C2_SCHEMA_DELTAS[..],
        &STANDALONE_LOOM_UPDATE_SCHEMA_DELTAS[..],
        MT109_C1_SCHEMA_DELTAS,
    ] {
        for (current, _) in deltas {
            schema_statements_enclosing(current, &mut spans);
        }
    }
    // The later MT-157 rowset binding changed the existing workspace-delete
    // definition after the MT-154 pairs were recorded. Upgrades must re-emit it.
    schema_statements_enclosing(
        "LET $workspace_delete_rows_1 = SELECT rich_document_id FROM knowledge_rich_documents WHERE workspace_id = $workspace;",
        &mut spans,
    );
    // MT-164 (revision 162): every indexed grant/access function, including the revision-161
    // document grant, is re-emitted so older lineages reach the resolve-first definitions.
    for name in INDEXED_GRANT_FUNCTIONS
        .into_iter()
        .chain(MT166_GRANT_FUNCTIONS)
    {
        schema_statements_enclosing(
            &format!("DEFINE FUNCTION OVERWRITE fn::{name}("),
            &mut spans,
        );
    }
    // MT-166: the protected_resources table statement carries the select-grant helper call.
    schema_statements_enclosing(
        "DEFINE TABLE OVERWRITE protected_resources TYPE NORMAL SCHEMAFULL",
        &mut spans,
    );
    // MT-168: the protected_resources parent index serves the workspace-delete child lookups.
    schema_statements_enclosing(MT168_PROTECTED_RESOURCES_PARENT_INDEX, &mut spans);
    for (start, end) in spans {
        if block.as_ref().is_some_and(|range| range.contains(&start)) {
            continue;
        }
        statements.push_str(&SCHEMA[start..end]);
        statements.push('\n');
    }
    statements
}

/// MT-168 (AC-168-3): the protected_resources parent index served to the workspace-delete lookups.
const MT168_PROTECTED_RESOURCES_PARENT_INDEX: &str = "DEFINE INDEX OVERWRITE protected_resources_parent_idx ON TABLE protected_resources FIELDS parent_resource_id;";
const MT168_RESOURCE_GRANTS_RESOURCE_INDEX: &str = "DEFINE INDEX OVERWRITE resource_grants_resource_idx ON TABLE resource_grants FIELDS resource_id;";

/// The complete `DEFINE FUNCTION OVERWRITE fn::<name>(` statement from [`SCHEMA`].
fn schema_function_definition(name: &str) -> &'static str {
    function_definition_in(SCHEMA, name)
}

fn function_definition_in<'a>(source: &'a str, name: &str) -> &'a str {
    let start = source
        .find(&format!("DEFINE FUNCTION OVERWRITE fn::{name}("))
        .expect("canonical schema defines the grant/access function");
    // Brace-aware end: a function body may close an inner block with a column-0 `};`
    // (fn::mt120_workspace_delete), which a plain "\n};" search would truncate.
    let end = surql_statement_end(source, start).expect("grant/access function terminates");
    &source[start..end]
}

const ARGUS_RECEIPT_SCHEMA_DELTAS: [(&str, &str); 2] = [
    (r####"DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL
    PERMISSIONS FOR select WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids) AND (aggregate_type != 'argus_action' OR (aggregate_id = payload.action_id AND correlation_id = payload.action_id AND kernel_task_run_id = 'argus:' + payload.connection_id AND session_run_id = 'argus:' + payload.connection_id AND idempotency_key = 'argus-action-receipt:' + payload.diagnostics_session_id + ':' + payload.action_id AND authority_action = 'create' AND authority_resource_id.resource_kind = 'flight_recorder' AND owner_account_id = payload.owner_account_id AND actor_principal_id = payload.actor_principal_id AND authenticated_session_id = payload.authenticated_session_id AND access_space_id = payload.access_space_id AND workspace_id = payload.workspace_id AND authenticated_session_id = record::id(authority_session_id) AND owner_account_id = record::id(authority_session_id.account_id) AND actor_principal_id = record::id(authority_session_id.principal_id) AND access_space_id = record::id(authority_session_id.access_space_id) AND actor_kind IN ['operator', 'toolgate'] AND actor_kind = authority_session_id.principal_id.actor_kind AND actor_id = authority_session_id.principal_id.actor_id))) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_index_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_loom_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt154_workspace_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt154_account_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt157_breakpoint_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::wp012_api_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::wp012_model_lane_receipt($this, false)
                FOR create WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids) AND (aggregate_type != 'argus_action' OR (aggregate_id = payload.action_id AND correlation_id = payload.action_id AND kernel_task_run_id = 'argus:' + payload.connection_id AND session_run_id = 'argus:' + payload.connection_id AND idempotency_key = 'argus-action-receipt:' + payload.diagnostics_session_id + ':' + payload.action_id AND authority_action = 'create' AND authority_resource_id.resource_kind = 'flight_recorder' AND owner_account_id = payload.owner_account_id AND actor_principal_id = payload.actor_principal_id AND authenticated_session_id = payload.authenticated_session_id AND access_space_id = payload.access_space_id AND workspace_id = payload.workspace_id AND authenticated_session_id = record::id(authority_session_id) AND owner_account_id = record::id(authority_session_id.account_id) AND actor_principal_id = record::id(authority_session_id.principal_id) AND access_space_id = record::id(authority_session_id.access_space_id) AND authority_session_id = $auth.id AND owner_account_id = record::id($auth.account_id) AND actor_principal_id = record::id($auth.principal_id) AND authenticated_session_id = record::id($auth.id) AND access_space_id = record::id($auth.access_space_id) AND actor_kind IN ['operator', 'toolgate'] AND actor_kind = authority_session_id.principal_id.actor_kind AND actor_id = authority_session_id.principal_id.actor_id))) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_index_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_loom_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt154_workspace_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt154_account_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt157_breakpoint_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::wp012_api_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::wp012_model_lane_receipt($this, true)
                FOR update, delete NONE;"####, r####"DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL
    PERMISSIONS FOR select WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_index_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_loom_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt154_workspace_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt154_account_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt157_breakpoint_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::wp012_api_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::wp012_model_lane_receipt($this, false)
                FOR create WHERE (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids)) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_index_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_loom_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt154_workspace_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt154_account_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt157_breakpoint_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::wp012_api_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::wp012_model_lane_receipt($this, true)
                FOR update, delete NONE;"####),
    (r####"DEFINE FUNCTION OVERWRITE fn::mt109_ledger_receipt($capability: option<string>, $event_type: string, $source: string, $aggregate: string, $payload: object, $wsids: array<string>) {
    IF $aggregate = 'argus_action' {
        IF array::len($wsids) != 1
            OR $capability != 'fr.ingest.native_editor'
            OR $source != 'handshake_native_argus'
            OR $event_type != 'TOOL_RESULT_RECORDED'
            OR array::sort(object::keys($payload)) != [
                'access_space_id', 'action', 'action_id', 'actor_principal_id',
                'after_revision', 'agent_id', 'agent_label', 'authenticated_session_id',
                'author_id', 'authority_source', 'before_revision', 'connection_id',
                'diagnostics_session_id', 'kind', 'owner_account_id', 'status',
                'window_id', 'workspace_id'
            ]
            OR $payload.kind != 'argus_action_receipt'
            OR $payload.authority_source != 'embedded_surrealdb_kernel_event_ledger'
            OR $payload.action NOT IN ['argus.click', 'argus.set_value', 'argus.show_context_menu']
            OR $payload.status NOT IN ['applied', 'failed']
            OR $payload.workspace_id != $wsids[0] { RETURN false; };
        FOR $key IN ['action_id', 'connection_id', 'agent_id', 'agent_label', 'window_id',
                     'author_id', 'diagnostics_session_id', 'owner_account_id',
                     'actor_principal_id', 'authenticated_session_id', 'access_space_id', 'workspace_id'] {
            IF !type::is_string($payload[$key]) { RETURN false; };
        };
        FOR $key IN ['action_id', 'connection_id', 'agent_id'] {
            IF !string::matches($payload[$key], /\A[A-Za-z0-9._:-]{1,96}\z/) { RETURN false; };
        };
        FOR $key IN ['agent_label', 'window_id'] {
            IF !string::matches($payload[$key], /\A[\x21-\x7e]{1,96}\z/) { RETURN false; };
        };
        IF !string::matches($payload.author_id, /\A[\x21-\x7e]{1,256}\z/)
            OR !string::starts_with($payload.action_id, 'argus-action-')
            OR !string::is_uuid(string::slice($payload.action_id, 13))
            OR !string::is_uuid($payload.diagnostics_session_id)
            OR $payload.diagnostics_session_id = '00000000-0000-0000-0000-000000000000'
            OR !type::is_int($payload.before_revision) { RETURN false; };
        IF $payload.before_revision < 0 { RETURN false; };
        IF $payload.after_revision = NULL { RETURN $payload.status = 'failed'; };
        IF !type::is_int($payload.after_revision) { RETURN false; };
        RETURN $payload.after_revision >= $payload.before_revision
            AND ($payload.status = 'failed' OR $payload.after_revision > $payload.before_revision);
    };
    RETURN array::len($wsids) = 1 AND (
        ($capability = 'fr.ingest.native_editor' AND $aggregate = 'native_editor_event'
            AND $source = 'native_editor_fr_ingestion' AND $payload.envelope.workspace_id = $wsids[0]
            AND (($payload.receipt_kind = 'native_editor_flight_recorder_pending' AND $event_type = 'FLIGHT_RECORDER_MIRROR_PENDING')
                 OR ($payload.receipt_kind = 'native_editor_flight_recorder_recorded' AND $event_type = 'FLIGHT_RECORDER_MIRROR_RECORDED')))
        OR ($capability = 'fr.ingest.runtime_chat' AND $aggregate = 'runtime_chat_event'
            AND $source = 'runtime_chat_fr_ingestion' AND $payload.workspace_id = $wsids[0]
            AND $payload.receipt_kind = 'runtime_chat_flight_recorder_recorded' AND $event_type = 'FLIGHT_RECORDER_MIRROR_RECORDED')
        OR ($payload.workspace_id = $wsids[0] AND (
            ($capability = 'memory.propose' AND $payload.receipt_kind = 'fems_memory_write_proposal'
                AND $aggregate = 'fems_memory_proposal' AND $source = 'fems_memory_proposal_intake' AND $event_type = 'ARTIFACT_PROPOSED')
            OR ($capability = 'memory.review' AND $payload.receipt_kind = 'fems_memory_write_review'
                AND $aggregate = 'fems_memory_proposal' AND $source = 'fems_memory_proposal_review' AND $event_type IN ['PROMOTION_ACCEPTED', 'PROMOTION_REJECTED'])
            OR ($capability = 'memory.commit' AND $payload.receipt_kind = 'fems_memory_write_committed'
                AND $aggregate = 'fems_memory_commit' AND $source = 'fems_memory_proposal_commit' AND $event_type = 'ARTIFACT_STORED'))));
};"####, r####"DEFINE FUNCTION OVERWRITE fn::mt109_ledger_receipt($capability: option<string>, $event_type: string, $source: string, $aggregate: string, $payload: object, $wsids: array<string>) {
    RETURN array::len($wsids) = 1 AND (
        ($capability = 'fr.ingest.native_editor' AND $aggregate = 'native_editor_event'
            AND $source = 'native_editor_fr_ingestion' AND $payload.envelope.workspace_id = $wsids[0]
            AND (($payload.receipt_kind = 'native_editor_flight_recorder_pending' AND $event_type = 'FLIGHT_RECORDER_MIRROR_PENDING')
                 OR ($payload.receipt_kind = 'native_editor_flight_recorder_recorded' AND $event_type = 'FLIGHT_RECORDER_MIRROR_RECORDED')))
        OR ($capability = 'fr.ingest.runtime_chat' AND $aggregate = 'runtime_chat_event'
            AND $source = 'runtime_chat_fr_ingestion' AND $payload.workspace_id = $wsids[0]
            AND $payload.receipt_kind = 'runtime_chat_flight_recorder_recorded' AND $event_type = 'FLIGHT_RECORDER_MIRROR_RECORDED')
        OR ($payload.workspace_id = $wsids[0] AND (
            ($capability = 'memory.propose' AND $payload.receipt_kind = 'fems_memory_write_proposal'
                AND $aggregate = 'fems_memory_proposal' AND $source = 'fems_memory_proposal_intake' AND $event_type = 'ARTIFACT_PROPOSED')
            OR ($capability = 'memory.review' AND $payload.receipt_kind = 'fems_memory_write_review'
                AND $aggregate = 'fems_memory_proposal' AND $source = 'fems_memory_proposal_review' AND $event_type IN ['PROMOTION_ACCEPTED', 'PROMOTION_REJECTED'])
            OR ($capability = 'memory.commit' AND $payload.receipt_kind = 'fems_memory_write_committed'
                AND $aggregate = 'fems_memory_commit' AND $source = 'fems_memory_proposal_commit' AND $event_type = 'ARTIFACT_STORED'))));
};"####),
];

fn argus_receipt_upgrade_statements() -> String {
    let spans = canonical_upgrade_spans(SCHEMA, &[
        "DEFINE TABLE OVERWRITE kernel_event_ledger ",
        "DEFINE FUNCTION OVERWRITE fn::mt109_ledger_receipt(",
    ]);
    assert_eq!(spans.len(), 2, "Argus successor must emit only its two changed definitions");
    let mut statements = String::new();
    for (start, end) in spans {
        statements.push_str(&SCHEMA[start..end]);
        statements.push('\n');
    }
    statements
}

const PRE_ARGUS_CURRENT_BASE_HEADERS: &[&str] = &[
    "DEFINE TABLE OVERWRITE documents ",
    "DEFINE FIELD OVERWRITE workspace_id ON TABLE documents",
    "DEFINE FIELD OVERWRITE title ON TABLE documents",
    "DEFINE FIELD OVERWRITE last_job_id ON TABLE documents",
    "DEFINE FIELD OVERWRITE last_workflow_id ON TABLE documents",
    "DEFINE FIELD OVERWRITE last_actor_id ON TABLE documents",
    "DEFINE FIELD OVERWRITE edit_event_id ON TABLE documents",
    "DEFINE FIELD OVERWRITE last_actor_kind ON TABLE documents",
    "DEFINE FIELD OVERWRITE created_at ON TABLE documents",
    "DEFINE FIELD OVERWRITE updated_at ON TABLE documents",
    "DEFINE TABLE OVERWRITE blocks ",
    "DEFINE FIELD OVERWRITE document_id ON TABLE blocks",
    "DEFINE FIELD OVERWRITE kind ON TABLE blocks",
    "DEFINE FIELD OVERWRITE sequence ON TABLE blocks",
    "DEFINE FIELD OVERWRITE raw_content ON TABLE blocks",
    "DEFINE FIELD OVERWRITE display_content ON TABLE blocks",
    "DEFINE FIELD OVERWRITE derived_content ON TABLE blocks",
    "DEFINE FIELD OVERWRITE derived_content.* ON TABLE blocks",
    "DEFINE FIELD OVERWRITE last_job_id ON TABLE blocks",
    "DEFINE FIELD OVERWRITE last_workflow_id ON TABLE blocks",
    "DEFINE FIELD OVERWRITE last_actor_id ON TABLE blocks",
    "DEFINE FIELD OVERWRITE edit_event_id ON TABLE blocks",
    "DEFINE FIELD OVERWRITE last_actor_kind ON TABLE blocks",
    "DEFINE FIELD OVERWRITE sensitivity ON TABLE blocks",
    "DEFINE FIELD OVERWRITE exportable ON TABLE blocks",
    "DEFINE FIELD OVERWRITE created_at ON TABLE blocks",
    "DEFINE FIELD OVERWRITE updated_at ON TABLE blocks",
    "DEFINE TABLE OVERWRITE kernel_event_ledger ",
    "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_membership(",
    "DEFINE TABLE OVERWRITE fems_memory_packs ",
    "DEFINE FIELD OVERWRITE pack ON TABLE fems_memory_packs",
    "DEFINE FIELD OVERWRITE pack.* ON TABLE fems_memory_packs",
    "DEFINE FIELD OVERWRITE navigation_memory_pack_id ON TABLE fems_memory_packs",
    "DEFINE FIELD OVERWRITE navigation_memory_pack_hash ON TABLE fems_memory_packs",
    "DEFINE FIELD OVERWRITE navigation_memory_source_membership ON TABLE fems_memory_packs",
    "DEFINE FIELD OVERWRITE navigation_memory_source_membership.*.* ON TABLE fems_memory_packs",
    "DEFINE TABLE OVERWRITE authenticated_sessions ",
    "DEFINE FIELD OVERWRITE parent_session_id ON TABLE authenticated_sessions",
    "DEFINE FIELD OVERWRITE ancestor_session_ids ON TABLE authenticated_sessions",
    "DEFINE FIELD OVERWRITE delegation_grant_edges ON TABLE authenticated_sessions",
    "DEFINE FIELD OVERWRITE delegation_grant_edges.* ON TABLE authenticated_sessions",
    "DEFINE FIELD OVERWRITE delegation_grant_edges.*.child_grant_id ON TABLE authenticated_sessions",
    "DEFINE FIELD OVERWRITE delegation_grant_edges.*.parent_grant_id ON TABLE authenticated_sessions",
    "DEFINE TABLE OVERWRITE protected_resources ",
    "DEFINE FIELD OVERWRITE external_resource_id ON TABLE protected_resources",
    "DEFINE FIELD OVERWRITE storage_locator_hash ON TABLE protected_resources",
    "DEFINE TABLE OVERWRITE resource_grants ",
    "DEFINE EVENT OVERWRITE mt109_authenticated_session_authorization_touch ON TABLE authenticated_sessions",
    "DEFINE FUNCTION OVERWRITE fn::mt109_session_row_live(",
    "DEFINE FUNCTION OVERWRITE fn::mt109_session_lineage_live(",
    "DEFINE FUNCTION OVERWRITE fn::mt109_session_live(",
    "DEFINE FUNCTION OVERWRITE fn::mt109_live_session(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_grant(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_record(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_custodian(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_read_grant(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_read_custodian(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_read_verifier(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_read_receipt(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_record_read(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_verifier(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_optional(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_start_matches(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_start(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_admission_manifest(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_admission_row(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_receipt(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_adoption(",
    "DEFINE FUNCTION OVERWRITE fn::mt109_ledger_receipt(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_ledger_read(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_search_contributors(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_search_evidence(",
    "DEFINE FIELD OVERWRITE authority_parent_resource_id ON TABLE kernel_event_ledger",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_workspace_create(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_resource_create(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_resource_read(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_association(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_create(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_read(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_full_read(",
    "DEFINE TABLE OVERWRITE artifact_publication ",
    "DEFINE FIELD OVERWRITE artifact_id ON TABLE artifact_publication",
    "DEFINE FIELD OVERWRITE artifact_resource_id ON TABLE artifact_publication",
    "DEFINE FIELD OVERWRITE workspace_external_id ON TABLE artifact_publication",
    "DEFINE FIELD OVERWRITE workspace_resource_id ON TABLE artifact_publication",
    "DEFINE FIELD OVERWRITE manifest_json ON TABLE artifact_publication",
    "DEFINE FIELD OVERWRITE manifest_sha256 ON TABLE artifact_publication",
    "DEFINE FIELD OVERWRITE producer_operation_id ON TABLE artifact_publication",
    "DEFINE FIELD OVERWRITE registration_version ON TABLE artifact_publication",
    "DEFINE INDEX OVERWRITE artifact_publication_artifact_unique ON TABLE artifact_publication",
];
const PRE_ARGUS_CURRENT_MODEL_LANE_HEADERS: &[&str] = &[
    "DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_envelope(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_message_lane_input(",
    "DEFINE FIELD OVERWRITE navigation_source_input.failstate_code ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.error_code ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.mt_status_id ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.micro_task_id ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.memory_pack_ref ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.memory_pack_hash ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.artifact ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.artifact.source_kind ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.artifact.run_id ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.artifact.artifact_binding_id ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.artifact.source_event_id ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.artifact.artifact_ref ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.artifact.artifact_manifest_ref ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.artifact.artifact_payload_ref ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.artifact.artifact_sha256 ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.artifact.content_hash ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.artifact.payload_json ON model_lane_authority",
    "DEFINE FIELD OVERWRITE navigation_source_input.artifact.source_event_seq ON model_lane_authority",
    // DX-172-STRING-JOIN-01: the three role identity functions changed in revision 172 and
    // are installed with the full model_lane source on this path.
    "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_read_authority(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_read_authority_snapshot(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_consumption_authority(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_creation_read_snapshots(",
    "DEFINE EVENT OVERWRITE model_lane_recovery_order_fence ON TABLE model_lane_recovery_order",
];
const PRE_ARGUS_CURRENT_PALMISTRY_HEADERS: &[&str] = &[
    "DEFINE TABLE OVERWRITE palmistry_durable_verifier ",
    "DEFINE TABLE OVERWRITE palmistry_watcher_custodian ",
    "DEFINE FIELD OVERWRITE registration_operation_id ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE process_uuid ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE diagnostic_session_id ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE launch_nonce ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE parent_pid ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE watcher_pid ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE parent_creation_time_100ns ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE watcher_creation_time_100ns ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE executable_sha256 ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE verifying_key_hex ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE original_started_at ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE original_start_hash ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE verifier_record_id ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE owner_account_id ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE actor_principal_id ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE access_space_id ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE workspace_id ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE authority_resource_id ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE authority_parent_resource_id ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE original_start ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE original_start.* ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE signed_native_registration_evidence ON TABLE palmistry_watcher_custodian",
    "DEFINE FIELD OVERWRITE signed_native_registration_evidence.* ON TABLE palmistry_watcher_custodian",
    "DEFINE INDEX OVERWRITE palmistry_watcher_custodian_identity_unique ON TABLE palmistry_watcher_custodian",
    "DEFINE INDEX OVERWRITE palmistry_watcher_custodian_registration_unique ON TABLE palmistry_watcher_custodian",
    "DEFINE TABLE OVERWRITE palmistry_watcher_adoption ",
    "DEFINE FIELD OVERWRITE operation_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE process_uuid ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE diagnostic_session_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE launch_nonce ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE original_started_at ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE original_custodian ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE verifier ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE event_ledger_event_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE input_hash ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE owner_account_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE actor_principal_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE access_space_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE workspace_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE authority_resource_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE authority_parent_resource_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE authority_grant_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE authority_session_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE authority_capability_id ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE authority_action ON TABLE palmistry_watcher_adoption",
    "DEFINE INDEX OVERWRITE palmistry_watcher_adoption_operation_unique ON TABLE palmistry_watcher_adoption",
    "DEFINE FIELD OVERWRITE start_record_id ON TABLE palmistry_watcher_adoption",
    "DEFINE TABLE OVERWRITE palmistry_watcher_admission_config ",
    "DEFINE FIELD OVERWRITE key_version ON TABLE palmistry_watcher_admission_config",
    "DEFINE FIELD OVERWRITE admission_verifier ON TABLE palmistry_watcher_admission_config",
    "DEFINE FIELD OVERWRITE installer_verifier ON TABLE palmistry_watcher_admission_config",
    "DEFINE FIELD OVERWRITE not_after ON TABLE palmistry_watcher_admission_config",
    "DEFINE FIELD OVERWRITE revoked_at ON TABLE palmistry_watcher_admission_config",
    "DEFINE INDEX OVERWRITE palmistry_watcher_admission_config_version ON TABLE palmistry_watcher_admission_config",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_admission_signin_scope(",
    "DEFINE ACCESS OVERWRITE palmistry_watcher_admission ",
    "DEFINE ACCESS OVERWRITE palmistry_watcher_permit_installer ",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_admission_permit_current(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_admission_actual_identity(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_admission_install(",
    "DEFINE TABLE OVERWRITE palmistry_watcher_operation_permit ",
    "DEFINE FIELD OVERWRITE operation_id ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE purpose ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE state ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE a_access ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE a_auth ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE a_token_id ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE a_jti ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE key_version ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE expires_at ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE manifest_hash ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE manifest ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE manifest.* ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE owner_account_id ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE actor_principal_id ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE access_space_id ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE workspace_id ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE authority_resource_id ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE authority_parent_resource_id ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE authority_grant_id ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE authority_session_id ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE authority_capability_id ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE authority_action ON TABLE palmistry_watcher_operation_permit",
    "DEFINE FIELD OVERWRITE grant_version ON TABLE palmistry_watcher_operation_permit",
    "DEFINE INDEX OVERWRITE palmistry_watcher_operation_permit_once ON TABLE palmistry_watcher_operation_permit",
    "DEFINE INDEX OVERWRITE palmistry_watcher_operation_permit_identity ON TABLE palmistry_watcher_operation_permit",
    "DEFINE EVENT OVERWRITE palmistry_watcher_operation_permit_immutable ON TABLE palmistry_watcher_operation_permit",
];

fn canonical_upgrade_spans(source: &str, headers: &[&str]) -> BTreeMap<usize, usize> {
    let mut spans = BTreeMap::new();
    for header in headers {
        assert_eq!(source.matches(header).count(), 1, "upgrade identity must occur exactly once: {header}");
        let start = unique_line_offset(source, header).expect("unique canonical upgrade identity");
        assert!(start == 0 || source.as_bytes()[start - 1] == b'\n', "upgrade identity must start a declaration: {header}");
        let end = surql_statement_end(source, start).expect("complete canonical upgrade statement");
        assert!(source[start..end].starts_with("DEFINE ") && header.contains(" OVERWRITE "));
        assert!(spans.insert(start, end).is_none(), "duplicate selected upgrade statement: {header}");
    }
    assert_eq!(spans.len(), headers.len());
    spans
}

fn pre_argus_current_upgrade_statements(production: bool) -> String {
    const LEDGER_HEADER: &str = "DEFINE TABLE OVERWRITE kernel_event_ledger ";
    let required_argus = canonical_upgrade_spans(SCHEMA, &[
        LEDGER_HEADER,
        "DEFINE FUNCTION OVERWRITE fn::mt109_ledger_receipt(",
    ]);
    assert_eq!(required_argus.len(), 2, "Argus requires its exact two canonical identities");
    let ledger_statement = required_argus
        .iter()
        .find_map(|(&start, &end)| {
            let statement = &SCHEMA[start..end];
            statement.starts_with(LEDGER_HEADER).then_some(statement)
        })
        .expect("Argus requires the complete canonical ledger declaration");
    let mut source_sets = vec![(SCHEMA, PRE_ARGUS_CURRENT_BASE_HEADERS)];
    if production {
        source_sets.push((include_str!("model_lane_schema.surql"), PRE_ARGUS_CURRENT_MODEL_LANE_HEADERS));
        source_sets.push((include_str!("palmistry_schema.surql"), PRE_ARGUS_CURRENT_PALMISTRY_HEADERS));
    }
    let mut result = String::new();
    let mut count = 0;
    for (index, (source, headers)) in source_sets.into_iter().enumerate() {
        let spans = canonical_upgrade_spans(source, headers);
        if index == 0 {
            for (start, end) in &required_argus { assert_eq!(spans.get(start), Some(end)); }
        }
        for (start, end) in spans { result.push_str(&source[start..end]); result.push('\n'); count += 1; }
    }
    assert_eq!(count, if production { 207 } else { 90 });
    // DX-172-GRANT-HOLDER-RESOURCE-READ-01 and MT-172: revision 172 changed these declarations, and the list before a
    // continuation already sends them. No definition is sent twice.
    let repeated = canonical_upgrade_spans(SCHEMA, &[
        "DEFINE TABLE OVERWRITE protected_resources ",
        "DEFINE FIELD OVERWRITE external_resource_id ON TABLE protected_resources ",
        "DEFINE FIELD OVERWRITE storage_locator_hash ON TABLE protected_resources ",
        "DEFINE FUNCTION OVERWRITE fn::mt120_workspace_create(",
    ]);
    let grant_spans = canonical_upgrade_spans(SCHEMA, &["DEFINE TABLE OVERWRITE resource_grants "]);
    let (&start, &end) = grant_spans.first_key_value().expect("canonical resource_grants declaration");
    let grant = format!("\n{}\n", &SCHEMA[start..end]);
    let member = member_enrollment_upgrade_statements();
    assert_eq!(result.matches(grant.as_str()).count(), 1, "Argus must emit the canonical resource_grants table once");
    assert_eq!(member.matches(grant.as_str()).count(), 1, "member enrollment must repeat the canonical resource_grants table once");
    let member = member.replacen(grant.as_str(), "\n", 1);
    for continuation in [member, revision166::upgrade_statements(production)] {
        let (before, after) = continuation
            .split_once(ledger_statement)
            .expect("Argus continuation repeats the canonical ledger declaration");
        assert!(
            (before.is_empty() || before.ends_with('\n'))
                && after.starts_with('\n')
                && !after.contains(ledger_statement),
            "Argus continuation must contain one complete canonical ledger declaration",
        );
        let mut piece = format!("{before}{after}");
        for (&start, &end) in &repeated {
            let statement = &SCHEMA[start..end];
            if result.contains(statement) {
                piece = piece.replace(&format!("{statement}\n"), "");
            }
        }
        result.push_str(&piece);
    }
    result
}


// Imported declarations are shared by every supported predecessor, including
// the newer lineages which do not consume the revision-160 delta emitter.
// Select their current canonical statements, never historical reconstruction
// literals or the entire schema transaction.
fn imported_schema_upgrade_spans() -> BTreeMap<usize, usize> {
    let mut spans = BTreeMap::new();
    for name in [
        "mt109_ledger_receipt",
        "wp012_navigation_receipt_semantics", "wp012_exact_loom_scope",
        "wp012_search_contributors", "wp012_api_receipt", "wp012_search_evidence",
        "wp012_model_lane_crdt_lease_receipt", "wp012_model_lane_proposal_receipt",
        "wp012_model_lane_crdt_receipt", "wp012_model_lane_receipt",
    ] {
        assert!(schema_statements_enclosing(
            &format!("DEFINE FUNCTION OVERWRITE fn::{name}("), &mut spans,
        ) > 0, "imported function must exist: {name}");
    }
    for table in ["kernel_event_ledger", "knowledge_retrieval_traces"] {
        assert!(schema_statements_enclosing(
            &format!("DEFINE TABLE OVERWRITE {table} "), &mut spans,
        ) > 0, "imported table replacement must exist: {table}");
    }
    for (table, fields) in [
        ("assets", &[
            "artifact_id", "artifact_binding_state", "artifact_retention_ttl_days",
            "artifact_binding_event_id",
        ][..]),
        ("atelier_collection", &["created_by", "updated_by", "scoped_name_key"][..]),
        ("atelier_collection_item", &[
            "source_path_ref", "source_url_ref", "linked_by", "updated_by", "updated_at_utc",
        ][..]),
        ("atelier_media_source_provenance_ref", &["run_ref", "updated_by"][..]),
        ("atelier_action_receipt", &["thread_id", "lease_claim_id"][..]),
        ("kernel_event_ledger", &[
            "owner_account_id", "actor_principal_id", "authenticated_session_id",
            "access_space_id", "workspace_id", "authority_grant_id",
        ][..]),
        ("knowledge_crdt_ai_edit_proposals", &[
            "proposal_id", "proposal_identity_key", "applied_update_id", "applied_update_sha256",
        ][..]),
        ("knowledge_retrieval_traces", &["contributor_manifest", "contributor_manifest.*.*"][..]),
        ("user_manual_tool_entries", &["origin"][..]),
        ("user_manual_feature_entries", &["origin"][..]),
    ] {
        for field in fields {
            assert!(schema_statements_enclosing(
                &format!("DEFINE FIELD OVERWRITE {field} ON TABLE {table} "), &mut spans,
            ) > 0, "imported field must exist: {table}.{field}");
        }
    }
    for (table, indexes) in [
        ("atelier_collection", &["ux_atelier_collection_scoped_name", "idx_atelier_collection_created_by"][..]),
        ("atelier_collection_item", &[
            "idx_atelier_collection_item_source_path_ref", "idx_atelier_collection_item_source_url_ref",
            "idx_atelier_collection_item_linked_by",
        ][..]),
        ("knowledge_crdt_ai_edit_proposals", &["pk_knowledge_crdt_ai_edit_proposals"][..]),
    ] {
        for index in indexes {
            assert!(schema_statements_enclosing(
                &format!("DEFINE INDEX OVERWRITE {index} ON TABLE {table} "), &mut spans,
            ) > 0, "imported index must exist: {table}.{index}");
        }
    }
    for line in SCHEMA.lines().filter(|line| {
        line.starts_with("DEFINE FIELD OVERWRITE navigation_semantic_input")
    }) {
        assert!(schema_statements_enclosing(line, &mut spans) > 0);
    }
    let start = SCHEMA.find("-- CKC 0337_atelier_ckc_search_tag_notes (MT-011). pg_trgm, pgvector and the")
        .expect("canonical imported Atelier block must exist");
    let commit = start + SCHEMA[start..].find("COMMIT TRANSACTION;")
        .expect("canonical imported Atelier block must terminate");
    let (revision172_start, _) = revision171::shared_block_span();
    let end = commit.min(revision172_start);
    for line in SCHEMA[start..end].lines().filter(|line| line.starts_with("DEFINE ")) {
        assert!(schema_statements_enclosing(line, &mut spans) > 0);
    }
    // Replay the complete current shared cohort after legacy definitions, including
    // changed navigation guards and declarations outside the imported transaction.
    spans.extend(canonical_upgrade_spans(SCHEMA, PRE_ARGUS_CURRENT_BASE_HEADERS));
    spans.extend(revision166::shared_upgrade_spans());
    spans
}

// Apply the imported closure last, within the original guarded transaction.
// Retire the old global collection key outside the DEFINE-only delta emitter.
// Select final canonical Member and shared Source027 declarations after legacy upgrades.
// Catalog revision selection and independently measured INFO pins remain caller-owned.
const MEMBER_CREDENTIAL_REVISION_BASELINE: &str = r###"DEFINE FIELD OVERWRITE credential_revision ON TABLE local_accounts TYPE option<int> DEFAULT NONE
    PERMISSIONS FOR select WHERE fn::mt109_live_session() AND id = $auth.account_id
    FOR create WHERE $value = 0 FOR update NONE;
UPDATE local_accounts SET credential_revision = IF password_verifier = NONE { 0 } ELSE { 1 },
    authorization_touch_nonce = authorization_touch_nonce ?? 0
    WHERE credential_revision = NONE RETURN NONE;
IF array::len(SELECT VALUE id FROM local_accounts
    WHERE credential_revision = NONE OR credential_revision < 0
        OR (password_verifier != NONE AND credential_revision = 0) LIMIT 1) != 0 {
    THROW 'HSK-CREDENTIAL-REVISION-BASELINE';
};
DEFINE FIELD OVERWRITE credential_revision ON TABLE local_accounts TYPE int DEFAULT 0 ASSERT $value >= 0
    PERMISSIONS FOR select WHERE fn::mt109_live_session() AND id = $auth.account_id
    FOR create WHERE $value = 0 FOR update NONE;
"###;

fn member_enrollment_upgrade_statements() -> String {
    let spans = canonical_upgrade_spans(SCHEMA, &[
        "DEFINE TABLE OVERWRITE kernel_event_ledger ",
        "DEFINE TABLE OVERWRITE local_accounts ",
        "DEFINE FIELD OVERWRITE account_key ON TABLE local_accounts ",
        "DEFINE FIELD OVERWRITE password_verifier ON TABLE local_accounts ",
        "DEFINE TABLE OVERWRITE principals ",
        "DEFINE FIELD OVERWRITE principal_key ON TABLE principals ",
        "DEFINE TABLE OVERWRITE access_spaces ",
        "DEFINE FIELD OVERWRITE space_key ON TABLE access_spaces ",
        "DEFINE TABLE OVERWRITE authenticated_sessions ",
        "DEFINE TABLE OVERWRITE protected_resources ",
        "DEFINE FIELD OVERWRITE external_resource_id ON TABLE protected_resources ",
        "DEFINE TABLE OVERWRITE resource_grants ",
        "DEFINE EVENT OVERWRITE mt109_local_account_authorization_touch ON TABLE local_accounts\n",
        "DEFINE EVENT OVERWRITE mt109_principal_authorization_touch ON TABLE principals\n",
        "DEFINE EVENT OVERWRITE mt109_access_space_authorization_touch ON TABLE access_spaces\n",
        "DEFINE TABLE OVERWRITE member_enrollments ",
        "DEFINE FIELD OVERWRITE operation_id ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE descriptor_hex ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE descriptor_sha256 ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE account_id ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE principal_id ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE access_space_id ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE account_name ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE token_digest ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE purpose ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE issued_at ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE expires_at ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE status ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE password_verifier ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE redemption_attempt_id ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE consumed_at ON TABLE member_enrollments ",
        "DEFINE INDEX OVERWRITE member_enrollments_operation_unique ON TABLE member_enrollments ",
        "DEFINE INDEX OVERWRITE member_enrollments_account_unique ON TABLE member_enrollments ",
        "DEFINE INDEX OVERWRITE member_enrollments_principal_unique ON TABLE member_enrollments ",
        "DEFINE INDEX OVERWRITE member_enrollments_space_unique ON TABLE member_enrollments ",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_admin_metadata(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_parent_metadata(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_source_current(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_issue_current(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_original_read(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_target_metadata(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_account_shape(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_principal_shape(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_space_shape(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_target_create(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_activate(",
        "DEFINE FIELD OVERWRITE issue ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE member_enrollment_origin ON TABLE local_accounts ",
        "DEFINE FIELD OVERWRITE member_enrollment_origin ON TABLE principals ",
        "DEFINE FIELD OVERWRITE member_enrollment_origin ON TABLE access_spaces ",
        "DEFINE FIELD OVERWRITE account_administration_lifetime ON TABLE protected_resources",
        "DEFINE FIELD OVERWRITE account_administration_lifetime.mode ON TABLE protected_resources",
        "DEFINE FIELD OVERWRITE account_administration_lifetime.expires_at ON TABLE protected_resources",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_vault_hex(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_vault_digest(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_vault_uuid(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_vault_shape(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_vault_current(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_vault_immutable(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_vault_update(",
        "DEFINE FIELD OVERWRITE original_request_hex ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE original_request_sha256 ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE vault_namespace ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE vault_reference ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE vault_issue_revision ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE vault_issue_state ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE vault_claim_id ON TABLE member_enrollments ",
        "DEFINE EVENT OVERWRITE wp012_member_vault_phase_guard ON TABLE member_enrollments\n",
        "DEFINE FIELD OVERWRITE credential_revision ON TABLE local_accounts ",
        "DEFINE EVENT OVERWRITE wp012_local_account_credential_revision ON TABLE local_accounts\n",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_actor(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_auth_row(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_without(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_metadata(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_source_current(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_issuer_current(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_targets_staged(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_staged(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_permit_shape(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_permit_read(",
        "DEFINE FIELD OVERWRITE attempt ON TABLE member_enrollment_redemption_permits ",
        "DEFINE FIELD OVERWRITE key_id ON TABLE member_enrollment_redemption_permits ",
        "DEFINE FIELD OVERWRITE a_auth ON TABLE member_enrollment_redemption_permits ",
        "DEFINE FIELD OVERWRITE a_jti ON TABLE member_enrollment_redemption_permits ",
        "DEFINE FIELD OVERWRITE state ON TABLE member_enrollment_redemption_permits ",
        "DEFINE FIELD OVERWRITE original ON TABLE member_enrollment_redemption_permits ",
        "DEFINE FIELD OVERWRITE account_before ON TABLE member_enrollment_redemption_permits ",
        "DEFINE FIELD OVERWRITE principal_before ON TABLE member_enrollment_redemption_permits ",
        "DEFINE FIELD OVERWRITE space_before ON TABLE member_enrollment_redemption_permits ",
        "DEFINE FIELD OVERWRITE phc ON TABLE member_enrollment_redemption_permits ",
        "DEFINE FIELD OVERWRITE prior_revision ON TABLE member_enrollment_redemption_permits ",
        "DEFINE INDEX OVERWRITE member_recipient_one_attempt_per_original ON TABLE member_enrollment_redemption_permits ",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_bound_permit(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_redemption_identity_read(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_redemption_password_read(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_revision_read(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_redemption_identity_update(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_consume(",
        "DEFINE ACCESS OVERWRITE member_enrollment_recipient_inspection ",
        "DEFINE ACCESS OVERWRITE member_enrollment_recipient_installer ",
        "DEFINE ACCESS OVERWRITE member_enrollment_recipient ",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_permit_create(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_complete(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_recipient_permit_update(",
        "DEFINE EVENT OVERWRITE wp012_member_redemption_permit_guard ON TABLE member_enrollment_redemption_permits\n",
        "DEFINE TABLE OVERWRITE member_enrollment_redemption_permits ",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_revoke_read(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_revoke_metadata(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_revoke_update(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_revoke_receipt(",
        "DEFINE FIELD OVERWRITE revocation_request_id ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE revocation_request_hex ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE revocation_source ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE revocation_source.* ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE revoker_credential_revision ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE revoked_at ON TABLE member_enrollments ",
        "DEFINE FIELD OVERWRITE member_login_binding ON TABLE session_exchange_credentials",
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_login_binding_current(",
        "DEFINE TABLE OVERWRITE member_enrollment_recipient_auth_config ",
        "DEFINE FIELD OVERWRITE key_id ON TABLE member_enrollment_recipient_auth_config ",
        "DEFINE FIELD OVERWRITE state ON TABLE member_enrollment_recipient_auth_config ",
        "DEFINE FIELD OVERWRITE verifier_hex ON TABLE member_enrollment_recipient_auth_config ",
        "DEFINE EVENT OVERWRITE member_recipient_provision_guard ON TABLE member_enrollment_recipient_auth_config\n",
        "DEFINE FIELD OVERWRITE first_owner_administration_origin ON TABLE local_accounts",
        "DEFINE EVENT OVERWRITE first_owner_administration_origin_immutable ON TABLE local_accounts",
        "DEFINE FUNCTION OVERWRITE fn::wp012_first_owner_workspace_actor(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_first_owner_workspace_claim(",
        "DEFINE TABLE OVERWRITE first_owner_administration_origins ",
        "DEFINE FUNCTION OVERWRITE fn::mt120_workspace_create(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_first_owner_workspace_receipt(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_first_owner_workspace_source(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_first_owner_workspace_sources(",
        "DEFINE FIELD OVERWRITE setup_operation_id ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE account ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE operator_principal ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE space ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE purpose ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE version ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE setup_receipt ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE setup_policy_version ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE created_at ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE first_workspace_state ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE first_workspace_receipt_nonce ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE first_workspace_operation_id ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE first_workspace ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE first_workspace_resource ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE first_workspace_grant ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE first_workspace_session ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE first_workspace_channel_hash ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE first_workspace_name ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE first_workspace_deadline ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE first_workspace_policy_version ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE first_workspace_original ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE confirmation_state ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE confirmation_operation_id ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE confirmation_actor_session ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE confirmation_channel_hash ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE confirmation_policy_version ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE administrator_principal ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE administration_resource ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE enroll_grant ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE revoke_grant ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE assign_grant ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE administration_lifetime ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE confirmation_receipt ON TABLE first_owner_administration_origins",
        "DEFINE FIELD OVERWRITE administrator_login_binding ON TABLE session_exchange_credentials",
        "DEFINE FIELD OVERWRITE administrator_login_binding ON TABLE authenticated_sessions",
        "DEFINE FUNCTION OVERWRITE fn::wp012_administrator_login_binding_current(",
        "DEFINE FUNCTION OVERWRITE fn::wp012_administrator_login_snapshot(",
    ]);
    assert_eq!(spans.len(), 169);
    let mut statements = String::from(MEMBER_CREDENTIAL_REVISION_BASELINE);
    for (start, end) in spans {
        statements.push_str(&SCHEMA[start..end]);
        statements.push('\n');
    }
    statements
}

const SESSION_LINEAGE_DEFAULT_BACKFILL: &str = "UPDATE authenticated_sessions SET ancestor_session_ids = ancestor_session_ids ?? [], delegation_grant_edges = delegation_grant_edges ?? [], authorization_touch_nonce = authorization_touch_nonce ?? 0 WHERE ancestor_session_ids = NONE OR delegation_grant_edges = NONE OR authorization_touch_nonce = NONE RETURN NONE;\n";

fn complete_imported_schema_upgrade(mut upgrade: String) -> String {
    let mut imported = String::from(
        "REMOVE INDEX IF EXISTS uq_atelier_collection_1 ON TABLE atelier_collection;\n",
    );
    for (start, end) in imported_schema_upgrade_spans() {
        let statement = &SCHEMA[start..end];
        if statement.starts_with("DEFINE INDEX OVERWRITE ") {
            // The closure owns the last canonical index build. An identical
            // earlier build must not race it inside the same engine transaction.
            upgrade = upgrade.replace(statement, "");
        }
        imported.push_str(statement);
        imported.push('\n');
    }
    imported.push_str(&member_enrollment_upgrade_statements());
    let mut imported = revision168::append_upgrade_statements(imported);
    let mut tail = revision171::upgrade_statements_after(
        false,
        revision171::PriorUpgrade::MemberEnrollmentAndModelLane,
    );
    // Earlier paths that install the MT-154 block already emit this exact function.
    let workflow = format!("{}\n", schema_function_definition("mt154_workflow_event"));
    if upgrade.contains(&format!("\n{workflow}")) {
        tail = tail.replacen(&workflow, "", 1);
    }
    imported.push_str(&tail);
    // Sessions persisted before the delegated-session lineage fields existed (e.g. revision 157)
    // carry NONE there; `DEFAULT []` applies only on CREATE, so a later record-user nonce touch
    // would fail coercion. Backfill the declared defaults once, after their DEFINE FIELDs.
    imported.push_str(SESSION_LINEAGE_DEFAULT_BACKFILL);
    const STATE_UPDATE: &str = "UPDATE ONLY handshake_schema_state:primary SET";
    assert_eq!(upgrade.matches(STATE_UPDATE).count(), 1,
        "supported upgrade must have one guarded final state update");
    upgrade.replacen(STATE_UPDATE, &format!("{imported}{STATE_UPDATE}"), 1)
}

/// The MT-164 revision-162 delta: every indexed grant/access function re-emitted verbatim from
/// [`SCHEMA`], in schema order, so fresh and upgraded stores carry identical definitions.
fn indexed_grant_upgrade_statements() -> String {
    let mut statements = String::new();
    for name in INDEXED_GRANT_FUNCTIONS
        .into_iter()
        .chain(MT166_GRANT_FUNCTIONS)
    {
        statements.push_str(schema_function_definition(name));
        statements.push('\n');
    }
    // MT-166: the protected_resources select permission now calls the select-grant helper.
    let (start, end) = schema_table_definition_bounds(SCHEMA, "protected_resources");
    statements.push_str(&SCHEMA[start..end]);
    statements.push('\n');
    // MT-153: the workspace-delete guard accepts saved views under the workspace grant.
    statements.push_str(schema_function_definition("mt120_workspace_delete"));
    statements.push('\n');
    // MT-153: loom_edges delete evaluates the endpoint clause before the workspace-delete guard.
    let (start, end) = schema_table_definition_bounds(SCHEMA, "loom_edges");
    statements.push_str(&SCHEMA[start..end]);
    statements.push('\n');
    // be669520 (update-only source backlinks) post-dates the exact revision-160/161/162 texts
    // (see schema_pre_backlink_update_only_hunks.json); re-emit the current backlinks table.
    let (start, end) = schema_table_definition_bounds(SCHEMA, "knowledge_document_backlinks");
    statements.push_str(&SCHEMA[start..end]);
    statements.push('\n');
    // MT-168: the workspace-delete child lookups are served by the protected_resources parent index.
    statements.push_str(MT168_PROTECTED_RESOURCES_PARENT_INDEX);
    statements.push('\n');
    statements
}

// Exact round08 source-only restoration; original revision164 proof remains independent.

// Exact source-only reversal of the navigation-provider delta. Live INFO and
// fresh/post-module reopen lineage remain independently unmeasured.

// Exact pinned WP012 revision164 restoration for retained predecessor fixtures.
// Test-only: current revision/INFO upgrade proof remains pending.

/// Stable v1 lineage identifier retained so existing embedded stores remain readable after the
/// legacy schema-provenance corpus is removed. New source integrity is proven independently by
/// [`DECLARATIVE_SCHEMA_CATALOG_SHA256`] and [`GENERATED_SURREALQL_SHA256`].
pub const SCHEMA_LINEAGE_SHA256: &str =
    "225ed19c0259ef121867ca5da1995813db0c48ee0cbfaded2d871e47b50f7fc1";
// The predecessor artifact is made from the frozen `schema_pre_mt109.surql`
// (see `mt139_exact_predecessor_upgrade_preserves_data_and_restarts_current`), so a change of
// schema.surql does not move it. The notes below are from the time when it followed schema.surql.
// MT-142 re-pin: it moves with the knowledge_rich_document_title_anchors block.
// MT-151 re-pin: moves again with loom_blocks.journal_key and storage_graph_anchors.
// MT-152 re-pin: moves again with fems_workspace_write_anchors, then with
// loom_folders.sibling_key / uq_loom_folders_sibling_key (I-152-2 sweep finding; offline
// recomputation, same derivation as the test).
const PREDECESSOR_GENERATED_SURREALQL_SHA256: &str =
    "cd6c96a495e65b24958c4583a3d9935645e25b765ff7403911e08c3c72804a7e";
// MT-142 re-pin: the synthesized predecessor store (at that time derived from the current schema.surql
// with the retired registry field) now carries knowledge_rich_document_title_anchors.
// MT-151 re-pin: it now also carries journal_key and storage_graph_anchors, with table catalog
// ids stripped (run mt142-LIB-20260911T124916Z, HANDSHAKE_SURREAL_PREDECESSOR_INFO_FINGERPRINT_MISMATCH observed).
// MT-152 re-pin: it now also carries fems_workspace_write_anchors (run mt142-LIB-20260911T162250Z,
// HANDSHAKE_SURREAL_PREDECESSOR_INFO_FINGERPRINT_MISMATCH observed).
// MT-152 re-pin (I-152-2 sweep finding): it now also carries loom_folders.sibling_key and its
// UNIQUE index (run mt142-LIB-20260911T234013Z, HANDSHAKE_SURREAL_PREDECESSOR_INFO_FINGERPRINT_MISMATCH observed).
const PREDECESSOR_SCHEMA_INFO_SHA256: &str =
    "3d704adc7ddbf6ec802567aaa614cacedc97f76123b18b66e8ed6ecd1ba81cde";
const PREDECESSOR_KNOWLEDGE_REGISTRY_SHA256: &str =
    "1f8443486cd7101babb56dd6264ffcf08538a1eae24016d2155b19d5eb6370b4";
// MT-142 re-pin: schema.surql gained knowledge_rich_document_title_anchors.
// MT-151 re-pin: schema.surql gained loom_blocks.journal_key and storage_graph_anchors.
// MT-152 re-pin: schema.surql gained fems_workspace_write_anchors, then
// loom_folders.sibling_key / uq_loom_folders_sibling_key (I-152-2 sweep finding).
// MT-150 re-pin: schema.surql gained loom_edges.event_ledger_event_id / idx_loom_edges_event
// (previous value 0b9e32329d735477064393a1406825f94aa55db94f6256e3206f02166ae13dc6, the MT-109
// pin, retained as PRE_MT150_GENERATED_SURREALQL_SHA256).
// MT-141 R9 re-pin: schema.surql moved the composite provenance-ref constraint onto
// atelier_media_source_provenance_ref.asset_id (previous value
// 5cc902f3afe7691b07338a6170a16a35535e6ff40a1c119a4ccc65c3464c7779, the MT-150 pin, retained as
// PRE_MT141_GENERATED_SURREALQL_SHA256).
// MT-141 V2-R2 re-pin: schema.surql changed loom_blocks.pin_order (ASSERT dropped), widened the
// knowledge_quick_switcher_recents kind unions, and gained the two
// knowledge_crdt_ai_edit_proposals applied-binding fields, and loom_block_view_fr_outbox.block_id
// lost its cascading REFERENCE (previous value
// 05b36f65e0f2328d389c7ca460f2b9846b13d3be527d16dadb244be6f8e3bcfd, the MT-141 R9 pin; the
// R9 hop was never a released lineage, so the MT-150 pin remains the allowlisted predecessor).
// MT-109 C1-FDELETE re-pin (Operator decision 2026-09-22): loom_canvas_boards gained an owner
// delete permission so an authorized workspace delete can remove its Canvas boards (previous value
// 2c2af7bda13f220bcb00841ffdd439f3d0e1fc4f07df0a9ff8b64d68e73a891f; rev 160 unreleased, re-pinned in place).
// MT-109 C1V-WS-CREATE-403 re-pin: mt109_workspace_reconciliation_queue now fires only for
// record-user creates (`$auth != NONE`), so privileged/system workspace creation no longer throws
// (previous value 7544939ae1b81363773e6eb050797c81ce9aa3926ba7ba32109c940e0dd06b36).
// MT-109 round-4 re-pin (Master Spec LM-RLS-001 / §2.3.13.12.4): record-user Loom creation of all
// spec content types, rich-document projection placements, and writer access to a same-id
// projection across a save (previous value 01a3f6068b040794f3c670b919a46324d283da1374f09a72c3a98bf24bfe2653).
// MT-109 C2 re-pin: workspace delete accepts account Loom block entities; loom_block update receipt;
// Canvas visual-edge / Atelier projection delete; standalone search-index update; memory surfaces;
// rich-document knowledge sources; backlink link kinds; rich-document projection placement
// receipts (previous value
// 79444332fefc2fe7cf5950152bb7d29ddbbd0452f30a17f4abb277b6cbb6504a); kb-c2 runs 03/18.
// MT-109 C3 re-pin: record-user permissions for the account-scoped Loom routes, the Loom endpoint
// helper and workspace/block Loom receipts (previous value
// dcb91130af87c675f199db0afa9483fbbc60dc40b925870dfd0bcf1b340e1049); kb-c3 run 04.
// MT-154 C4 re-pin (batch MT-153..MT-157): record-user permissions for the account-scoped
// non-Loom surfaces, owner_account_id on account-global tables, job/workflow predicates, the Loom
// identity guard and the MT154_AUTHORITY block (previous value
// 41bbb694d0b7c45a5fcd95eb71f0010d1b28ca09440b9593f6f769bac8b55121); kb-c4 runs 26/28.
// MT-154/MT-158 re-pin: kernel_crdt_updates owner-delete permission (workspace delete cascade),
// mt_iterations/dependencies owner_account_id + permissions, the per-account dependency-graph
// anchor branch and fn::mt158_dependency_graph_scope (previous value
// ba67f200ef98758d62b2b307efae4efdc220d1ef07bf6ef44551ce389d57d271); kb-c4 run 82 (equals
// sha256 of schema.surql).
// MT-159 re-pin: owner-scoped Locus keys (key ASSERTs, (owner_account_id, id) indexes, create
// permission owner-key check, fn::mt159_locus_key_id / fn::mt159_locus_key_is_own) (previous
// value 35ce1b4d6578eedd5ef6f054f3b70432f94b2728fd9ae98cd4d35dd32e8974be); kb-c4 run 101.
// MT-159 re-pin: job-scoped record-user permissions on model_sessions / model_session_checkpoints /
// model_session_messages (previous value
// 27528c0e71735b81fbaa798dabb9e35b3805a16166db450d86fec4baaa32c38f); kb-c5 run 05 (equals sha256 of
// schema.surql). DECLARATIVE_SCHEMA_CATALOG_SHA256 is unchanged by this batch (kb-c5 run 05).
// MT-164 re-pin (revision 162): the five grant/access functions resolve the protected resource
// first (previous value 009ee238f7935479a9c507f8b1e8cc59ef306dd80765b8e74bc9665909d7a3f2, retained
// as PRE_INDEXED_GRANT_GENERATED_SHA256); statically derived as sha256 of schema.surql.
// DECLARATIVE_SCHEMA_CATALOG_SHA256 is unchanged (no definition added, removed or renamed).
// MT-164 remediation_v1 re-pin (revision 162 unreleased, re-pinned in place): the five functions
// bind $auth ids to LET params (indexable) and use sequential early exits (previous value
// ac24898e4066cc8ead849bf302014a8b4e324cf49c035d737c75b6aef805ccdb); sha256 of schema.surql.
// MT-166 re-pin (revision 162, re-pinned in place): protected_resources select grant through
// fn::mt166_resource_select_grant and flattened LET-bound fn::mt109_ledger_access (previous value
// 1d6109d84aa9bbe146572040408f23c2e10d3a90261c961c973a824dc205438d); sha256 of schema.surql.
// MT-153 re-pin (revision 162, re-pinned in place): fn::mt120_workspace_delete accepts saved views
// (view_def) under the workspace delete grant (previous value
// ad8af766863b079f8eb2f37d5f8bb7f973319a981e7e25f950a5c00095bc5667); measured by WP validator
// PIN-MEASURE on 8ff1565d (MT-153.json pin_measure_20261001_8ff1565d).
// MT-153 attempt-2 re-pin: the knowledge-entity loop recognises a view entity by its block while
// it exists, else by create-time provenance with no protected resource (previous value
// 763ef641f8b7ac64878e0fc733e8079a9ba5009858121001af6f9ae05091e048); measured by WP validator
// PIN-MEASURE on 1ff1821f (MT-153.json pin_measure_20261001_1ff1821f).
// MT-153 re-pin: loom_edges FOR delete evaluates the endpoint clause before
// fn::mt120_workspace_delete (previous value
// ac8d7465ad9ceb66aed0cef0107971db4a3c13a95c4ebd0312a127bb9bf8a70f); measured by WP validator
// PIN-MEASURE on 94ba0ed1 (MT-153.json pin_measure_20261001_94ba0ed1).
// MT-168 re-pin (revision 162, re-pinned in place): the seven resource_grants lookups select by the
// resource_grants_exact_idx key only and filter the candidates in a second step (previous value
// 3e9333cc67e21a126ae2759673f27bd7fe6b9cb8fa7b477fc8e2889ab1c3095b); sha256 of schema.surql.
// MT-168 AC-168-3 re-pin: fn::mt120_workspace_delete index-served lookups and the
// protected_resources_parent_idx index (previous value
// 464772928f331dc7d88460456bc64161401462a9e42deff281935db56dff7734); sha256 of schema.surql.
// MT-170 re-pin: loom_edges projection branch admits standalone same-workspace targets (previous
// value 8452a3f9bfdff502dafbb1ed7d6e7df60ce70ae47f3557edb13c391bf7b38513); sha256 of schema.surql.
// MT-168 CURRENT generated pin; schema-info awaits independent measurement.
// MT-173 navigation and registry publication witness: exact LF source hash; original source pin already drifted.
// Added 43 authored closed fields, one function and one collection subtype.
// Existing collection subtype count also drifted (57 observed source nestings, 56 declared).
// Live INFO, shared/module catalog ownership and compatible reopen lineage remain unmeasured.
// MT-174 engine-profile declarations: exact source/catalog pins include five functions,
// one authored field and one event. Live INFO and compatible reopen remain unmeasured.
// DX-172-ROW8-BEFORE-AFTER-PERMS-01 re-pin (revision 172, re-pinned in place): member update
// gates use current-row predicates and fn::mt109_live_session returns false for a
// non-session record auth (previous value
// 326c1f838869d8bcc635caf1c333d2266324e66f5912b070412e6859d0751c53); sha256 of schema.surql.
// Round 2 re-pin: staged target keys are member-creatable (space_key) and recipient-readable
// (previous value 56a277bf42f2f88c16ed936950ba848319ea6b4718f523ebf0b66c0150e2d14d, commit 240c51c2).
// Round 3 re-pin: the matching recipient reads its issuer workspace external id, administration
// lifetime and issuer principal key (previous value
// 242879f6c2fcab0f078e5100fc9ab3e2c1373c74ba2420e06be77a3a7c2b5b6f, commit d40193b9).
// DX-172-FN-ISOLATED-VARS-01 re-pin: functions take formerly ambient bindings as explicit `any`
// parameters (previous value b2aa50a71f9c2f35721e6ff265e5d6c831f67ae16db8c83f57f36040787b44a9,
// commit 963220e5); sha256 of the LF schema.surql bytes.
// DECLARATIVE_SCHEMA_CATALOG_SHA256 is unchanged (no definition added, removed or renamed).
// DX-172-STRING-JOIN-01 re-pin: array-first string::join calls now use array::join (previous
// value 2f703af0839a009c4db74c95d61b9abcc8f68426916989df3307ceabf4b999bc, commit 5dcae1bc);
// sha256 of the LF schema.surql bytes.
// DX-172-ACTOR-KIND-MAP-01 re-pin: ledger actor kinds are compared through the new
// fn::wp012_kernel_actor_kind (previous value 96989e8760415f33de33d51e1bf14c9ff9600e70930024e576173549c477d507,
// commit c4c425dc); sha256 of the LF schema.surql bytes.
// DX-172 dbg-12 re-pin: proposal receipts return false while their proposal row is absent
// (previous c996aef1320f3dde5fbd871de6a484ee578dd14ab704041bf45f6f7e8d4d7473, commit f351057f);
// sha256 of the LF schema.surql bytes.
// DX-172 dbg-13 re-pin: account-scoped proposal event links rely on the unmasked proposal
// identity instead of a record-user record::exists() (previous 7fe406fef23dcbe67761c73e4062ba45da833f6a6735b3e70c44474b51a6484e,
// commit 4614ed6b); sha256 of the LF schema.surql bytes.
// DX-172 dbg-15 re-pin: the proposal apply receipt reads payload.applied_update_id
// (previous 551c0cd25f48ba6811cb455f68c69a87e4faceddb0d91f4f73595dbdda5c9bd7, commit 5f5dd6c8); sha256 of the LF schema.surql bytes.
// MT-172 batch-08 re-pin (reviewer read reverted, role-create readback workspace binding; previous
// 9545b4fa465b9042e238bb8435c826061732165cb07fcf9649dd2a16a4731dba); sha256 of the LF schema.surql bytes.
// MT-172 batch-07 re-pin (DX-172-CRDT-REVIEWER-RECEIPT-READ-01, own-ledger workspace binding; previous
// ca8df19549ebe9588182e0a35258936f25c2e90e24315e8582f4be3be0492cda); sha256 of the LF schema.surql bytes.
// MT-172 batch-06 re-pin (DX-172-CRDT-OWN-LEDGER-READ-01, DX-172-ROLE-CREATE-READBACK-01; previous
// 7f40e242696f0f13090ffd91491b4784447f03b7b1f9f1a27dd0dddf3afac826); sha256 of the LF schema.surql bytes.
// MT-172 batch-05 re-pin (DX-172-LINKED-LEDGER-READ-01, DX-172-GRANT-HOLDER-RESOURCE-READ-01;
// previous f99debe502fdca4272e2aac987d304f506e6e59e032e2f3148fd4c5357477661); batch-05 f3 manifest.
// MT-172 batch-14 re-pin (authorized recovery_event receipt branch in fn::wp012_model_lane_receipt,
// MT-172.json#host_lead_decision_20261216_recovery_event_ledger_branch (incl. amendment read_admission), the checkpoint receipt fence and checkpoint_receipt_read_admission,
// MT-172.json#host_lead_decision_20261216_statement_context_fence amendment checkpoint_fence_relocation;
// previous 5edcfcbecc132e17ded4dd32aa3f68b48b4e1082addac77d738d30c9a644353d); sha256 of the LF schema.surql bytes.
// MT-172 r09 immutable lease and MT status receipts, previous 3f60ebb80919410e78eea2f30b96b8d0fd2700a1e8a60e48a551e4cc540afc69.
// MT-172 the kernel_event_ledger read permission tries the row receipt first for recovery_execute, ahead of
// its unchanged alternatives; the receipt still checks the live session itself. Previous 67f2ab4c25163e884d349efc0a0febbe84e18c979a319e1aaf734ab9376bc0e0.
// MT-172 a routing transition reads the receipt of an ended or restarted lane. Previous 4fd5c3a1677fb103ae6c7ccc516be32b5285123518dc16a430c64b77a40b20bc.
// MT-172 round 52: reads of ended and restarted lanes, deletes by the workspace owner, reads that use their index, the
// search of blocks, and the crash watcher that is connected later. Previous 79d58de470737dffc5054270e6aa5a2164951d46376f8111bad857fe77c5b3ee.
// MT-172 the check of a session row reads the row itself. Previous 993750262767efec0c4d26c83b79aa114c9c7f8b7dc2a1208348687b84450e54.
// Revision 173: fn::wp012_member_parent_metadata asks for a right on the administration row, fn::mt120_document_delete names its index, idx_knowledge_sources_rich_document and loom_canvas_placements.atelier_refs are new. Revision 172 keeps its own pin in schema_revision172.rs.
pub const GENERATED_SURREALQL_SHA256: &str =
    "f2df7cc0528d1527bb578b86c576133f7031190eb84eb6176ab05e214c4b7412";
// MT-142 re-pin: catalog identities gained the knowledge_rich_document_title_anchors objects.
// MT-151 re-pin: catalog identities gained the journal_key field/index and the
// storage_graph_anchors objects.
// MT-152 re-pin: catalog identities gained the fems_workspace_write_anchors objects, then the
// loom_folders sibling_key field/index (I-152-2 sweep finding).
// MT-150 re-pin: catalog identities gained the loom_edges event_ledger_event_id field/index
// (previous value 9881bff3f6bd7d02797fb95c88ad51f1ae6f19777f89477e3285cc014c37d014, MT-109).
// MT-141 re-pin: catalog identities gained the atelier_saved_search_retrieval_projection objects and
// the changed atelier_media_source_provenance_ref.asset_id definition (previous value
// 70e5b64ba1141642e37bf7fff598b596f82cc7520cec40829a442fb2cced2754, MT-150).
// MT-141 V2-R2 re-pin: catalog identities changed for loom_blocks.pin_order, the
// knowledge_quick_switcher_recents kind unions, and gained the two ai_edit applied-binding
// fields (previous value b90f7345927316be15eb3f7bca0ba033df064d16326d37e3942677ecb84ce99c, the
// MT-141 R9 pin); observed by `declarative_schema_catalog_is_complete_and_content_sensitive`.
// MT-109 C3 re-pin: Loom record-user permissions and fn::mt120_loom_endpoint_access (previous
// 01e4c14cc6e3d75239c053974c5de2c4168c2ae50d76d3f418819ce7d7e993fd); kb-c3 run 04.
// MT-154/MT-158 re-pin (same batch as GENERATED_SURREALQL_SHA256; previous
// c6a1846bd23c9706a61feac9f267b6f32c77fb8f1b5faa2358d88b2d83a42436); kb-c4 run 82.
// MT-159 re-pin (previous 54b282b48cf22a2f02ae0d2964b659b01c53da3177c9e95ae5d70dce358fce7c); kb-c4
// run 101.
// MT-166 re-pin: catalog identities gained function:fn::mt166_resource_select_grant (previous
// a50bd154872a5cffe14e3d1ffe8823852d70a76f4a7a2853ecd91736f461238c); statically derived with the
// compiled_schema_catalog_entries algorithm (reproduces the previous pin on the unchanged source).
// MT-168 re-pin: catalog identities gained index:protected_resources:protected_resources_parent_idx
// (previous 50d3244b292a63e7928a04ce9fc9f7c575580531f20167441b6e802cdfc27a8e); statically derived
// with the compiled_schema_catalog_entries algorithm (reproduces the previous pin on the unchanged source).
// DX-172-ACTOR-KIND-MAP-01 re-pin: catalog identities gained function:fn::wp012_kernel_actor_kind
// (previous 229bc04f5c19a48ed29a8205b2a286b5b73ba898634c61d67d1dc516c18ec1fc); statically derived
// with the compiled_schema_catalog_entries algorithm (reproduces the previous pin on the unchanged source).
// MT-172 batch-05 re-pin: catalog identities gained function:fn::wp012_model_lane_linked_ledger_read and
// function:fn::wp012_resource_grant_holder_read (previous
// caf58439025291d2ced53e42690ffeafc0c3a50ca6f1a31cf102c2ff7a6d7f03); batch-05 f3 manifest.
// MT-172 batch-06 re-pin: catalog identities gained function:fn::wp012_model_lane_crdt_own_ledger_read
// (previous 4a16ae801c58fe88a9ef28de880676eb37fb16405100a23f885be35515067b62); batch-06 p2 manifest.
// MT-172 batch-07 re-pin: catalog identities gained function:fn::wp012_model_lane_crdt_reviewer_receipt_read
// (previous 820fac0236b9cadc78ceefb84f92c95c297caf13d5862c6261bbe071cd72ddf6); batch-07 f1 manifest.
// MT-172 batch-08 re-pin: the reviewer function is reverted, so the catalog identities equal batch-06's
// (previous 5259ba150cae47f8d29ea96d3fbf8873dafa7ce542f0656765317da16e3d20e4); batch-08 f2 manifest.
// MT-172 round 52 re-pin: catalog identities gained 13 functions, fn::wp012_search_block_read and twelve
// fn::wp012_palmistry_ functions (previous 1341a1fa9c14b19799b2988e5659ad9d38c6882261636fd66192ca03d5e9b482);
// statically derived with the compiled_schema_catalog_entries algorithm (reproduces the previous pin on its source).
// Revision 173 re-pin: catalog identities gained index:knowledge_sources:idx_knowledge_sources_rich_document and field:loom_canvas_placements:atelier_refs (previous
// 723bce3b63466d2ccab127c74e15f17b336da8e5c74295cffec149a7851f8267); derived in the same way.
// Revision 173 re-pin: 136 more identities, listed in schema_revision172.rs (previous
// 1e3b9253144e295735c55fb5d0de207c0d556253208b46c74646eec79cda6f4a); derived in the same way.
pub const DECLARATIVE_SCHEMA_CATALOG_SHA256: &str =
    "8f705b71bb15e86ed1496a84f57f0c3a17aae94e2065149e271e38ee000e4d8b";
// MT-142 re-pin: the seed gained the rich_document_title_anchors registry row (63 rows).
pub const KNOWLEDGE_SCHEMA_REGISTRY_SEED_SHA256: &str =
    "64d0711c5273c6eb103c3d574b2f7ee98d9d0ebfd46e9c25ad65908b46573b75";
/// Fresh-engine STRUCTURE fingerprint captured with the product-locked SurrealDB 3.2.0
/// engine family after applying the generated schema to an absent RocksDB path.
// MT-142 re-pin: live STRUCTURE fingerprint with knowledge_rich_document_title_anchors applied.
// MT-151 re-pin: live STRUCTURE fingerprint with journal_key and storage_graph_anchors applied
// and engine table catalog ids stripped (see `inspect_schema`); run mt142-LIB-20260911T124916Z,
// `mt139_current_schema_info_pin_matches_fresh_mem_catalog`, and reached identically by the
// in-place MT-151 upgrade (`mt151_exact_mt142_pin_upgrade_materialises_journal_key_and_restarts_current`).
// MT-152 re-pin: live STRUCTURE fingerprint with fems_workspace_write_anchors applied; run
// mt142-LIB-20260911T160117Z, `mt139_current_schema_info_pin_matches_fresh_mem_catalog`, and
// reached identically by the in-place MT-152 upgrade
// (`mt152_exact_mt151_pin_upgrade_adds_fems_write_anchors_and_restarts_current`).
// MT-152 re-pin (I-152-2 sweep finding): loom_folders.sibling_key / uq_loom_folders_sibling_key
// applied; run mt142-LIB-20260911T233822Z, `mt139_current_schema_info_pin_matches_fresh_mem_catalog`
// observed, and reached identically by both in-place MT-152 upgrade proofs.
// MT-150 re-pin: live STRUCTURE fingerprint with loom_edges.event_ledger_event_id /
// idx_loom_edges_event applied (previous value
// f58198becbec2c5d922d98ae742596ba603566d53c6c8c5b90447aaf1c9c0384, the MT-109 pin, retained as
// PRE_MT150_SCHEMA_INFO_SHA256); observed by `mt139_current_schema_info_pin_matches_fresh_mem_catalog`
// and reached identically by the in-place MT-150 upgrade
// (`mt150_exact_mt109_pin_upgrade_adds_loom_edge_receipt_field_and_restarts_current`).
// MT-141 R9 re-pin: live STRUCTURE fingerprint with the provenance-ref constraint on
// atelier_media_source_provenance_ref.asset_id (previous value
// a4a7ef4c4f92e25186dcb4d0f331d22b150687b4102786d3a9a871028e7e93e7, the MT-150 pin, retained as
// PRE_MT141_SCHEMA_INFO_SHA256); observed by `mt139_current_schema_info_pin_matches_fresh_mem_catalog`
// and reached identically by the in-place MT-141 upgrade
// (`mt141_exact_mt150_pin_upgrade_moves_provenance_ref_constraint_and_restarts_current`).
// MT-141 V2-R2 re-pin: live STRUCTURE fingerprint with the pin_order ASSERT dropped, the
// quick-switcher kind unions widened, the ai_edit applied-binding fields applied and the
// block-view outbox `block_id` REFERENCE dropped (previous value
// 91ed6b88d18917d21bb31bfde164ba0d46c8e8f17e87f36f34ca8ff762f12ff6, the MT-141 R9 pin);
// observed by `mt139_current_schema_info_pin_matches_fresh_mem_catalog` (kb-v2 run 41,
// MT139_CURRENT_SCHEMA_INFO_SHA256).
// Revision 158 measured by the independent MT-109/wpv-v20 embedded-engine probes.
// MT-109 C1-FDELETE re-pin: loom_canvas_boards owner delete permission applied (previous value
// c12100ea03d08fe923149b1a128d7ebf1d30ac17d4ef7eb1d77e28d52f0191df); observed by
// `mt139_current_schema_info_pin_matches_fresh_mem_catalog` (kb-c1 run 42).
// MT-109 C1V-WS-CREATE-403 re-pin: record-user-only workspace reconciliation event (previous value
// 8955551a907913596f6751ac4a96ad4686b9c98889c293310900874cc06a1ca8); kb-c1 run 54.
// MT-109 round-4 re-pin (previous d06f44fd00b2525e93d55d4884a81d092a26c4e08b486da3b03b4671a035d3eb);
// kb-c1 run 76.
// MT-109 C2 re-pin (previous a99410f0c48491e110068e2d10d3ab0fc526073b6af749ce17afb85fe7e549f6); kb-c2 runs 03/18.
// MT-109 C3 re-pin (previous 13be68fc1edba9476e4cdd2db98f51b02ee33190683472fca3bb4cf57ee7225c); kb-c3 run 04.
// MT-154/MT-158 re-pin (previous ad5ff085fc07966c351da7cd56e2e423577d8ff58240d97a25ee5107048eb363);
// kb-c4 run 82.
// MT-159 re-pin (previous 5cb894682f37a18549316cc96e73167171ec21fa71e381da55f6d25d507e52f3);
// kb-c4 run 101.
// MT-159 re-pin: model_session* job-scoped permissions (previous
// 33f106de7ee1f2f5caa33fe7e2de5e61ba7d563d8064c727c89248dbc43fa86c); kb-c5 run 05.
// MT-154 re-pin after d6d43a87 applied DDL: independent fresh embedded stores at
// 4ffda19b observed f8902e15... (MT-109/wpv-c3x/logs/round-4ffda19b.stderr.log:
// 3224, 3240, 3258). Keep the canonical INFO comparison and predecessor pins intact.
// MT-157 LET-bound workspace-delete rowsets and the later calendar receipt predicate:
// the frozen 3596f28d union independently measured this current INFO fingerprint in
// mt109_authority_catalog_pins_are_deterministic and mt139_current_schema_info_pin_matches_fresh_mem_catalog.
// Historical predecessor pins remain unchanged.
// MT-154 V14: current INFO, Loom and Atelier pins independently measured on a7ae3657.
// PIN-MEASURE artifact pins.txt SHA256: 643c0390430dfa0f10db5cafbd4b646e32fa34153739397d9470adc735695060.
// MT-164 re-pin (revision 162): the five grant/access functions resolve the protected resource
// first (previous value 99a02cba2ef3a195bb49013d86a19e20e02e58a05363b39c46ddda4ebacc0c9a, retained as
// PRE_INDEXED_GRANT_INFO_SHA256); measured by WP validator PIN-MEASURE MT164-PIN-MEASURE-20260929
// on 179ffc1f (MT139_CURRENT_SCHEMA_INFO_SHA256 / MT109_CURRENT_AUTHORITY_INFO_SHA256).
// MT-164 remediation_v1 re-pin: LET-bound grant lookup and flattened grant functions (previous
// 50b06dab0370f14fce0b3591b94abf87420957aa8258117f40563f42be3d29b4, the ee9efaba pin); measured by
// WP validator PIN-MEASURE 2 on 4d4f7e12 (MT-164.json validation.pin_measurement_2).
// MT-166 re-pin: protected_resources select grant helper and flattened ledger access (previous
// ca2d667c22b022170d1e1ec6419dcd809bdeca385fae9cd972205a89ff9af573); measured by WP validator
// PIN-MEASURE on e012e80d (MT-166.json validation.pin_measurement_1).
// MT-153 re-pin: fn::mt120_workspace_delete accepts saved views (view_def) (previous
// 81a9de3dfbaaf65fdbd2e57ad31e9bec7dd01865e871819d4bf4664cb13a718d); measured by WP validator
// PIN-MEASURE on 8ff1565d (MT-153.json pin_measure_20261001_8ff1565d;
// MT139_CURRENT_SCHEMA_INFO_SHA256 / MT109_CURRENT_AUTHORITY_INFO_SHA256).
// MT-153 attempt-2 re-pin (previous f2e350dd28ef2cd87e75ea4aaf38f79244f5fda3fdc4f6bed42bde3d4682892d);
// measured by WP validator PIN-MEASURE on 1ff1821f (MT-153.json pin_measure_20261001_1ff1821f).
// MT-153 re-pin: loom_edges delete OR reorder (previous
// 0fa659b50938c531101082bfa5a3d626f4ec3646cd4722b39d97e103fb6f3148); measured by WP validator
// PIN-MEASURE on 94ba0ed1 (MT-153.json pin_measure_20261001_94ba0ed1).
// MT-168 PIN-MEASURE PENDING: the seven grant function bodies changed (key-only candidate lookup),
// fn::mt120_workspace_delete changed and protected_resources gained protected_resources_parent_idx;
// MT-170 CURRENT schema-info pin; fresh-Mem canonical measurement on c1f8d7cd.
// Revision 165 awaits independent BASE INFO measurement and confirmation.
// Revision166 measured by the owning test; independent confirmation remains required.
pub const EXPECTED_SCHEMA_INFO_SHA256: &str = "6f3dfff2786829ca4c54d54680b763289cb17deaf82867ab1fe1d87cdaac4116";
// MT-141 R9 re-pin: atelier_media_source_provenance_ref.asset_id definition changed (previous
// value 25cd85bc8267363891ef9bcece05b2e41b4aa0762e8384f86f4a1563e1d43585, MT-150).
// MT-141 re-pin (second hop): the atelier catalog gained atelier_saved_search_retrieval_projection
// (previous value 4d3f739296e5b59bd3962c0fab23180dd5e3363b8fc7ad277dc6ba17da9f1c63, the asset_id-only
// MT-141 pin; before that 25cd85bc8267363891ef9bcece05b2e41b4aa0762e8384f86f4a1563e1d43585, MT-150).
// MT-109 round-4 re-pin: fn::mt120_resource_create / fn::mt120_loom_receipt admit all spec Loom
// content types (previous ad696e28be444fd68b39f4c280400ae4914c17234ed0888794df75ed1de6483c).
// MT-109 C2 re-pin: Atelier projection delete follows the workspace delete grant (previous
// ed84249709a9ab9c3c7d4304859732fac8373d0001a27aa84685c319e6a6a04a).
// MT-109 C3 re-pin: fn::mt120_loom_endpoint_access and the Loom receipt branches (previous
// f8909f93910491ac4c95bb8f4b567dd2c572b6e08b5ca899fb0b223dbb2ca411); kb-c3 run 04.
// MT-164 re-pin: the Atelier catalog carries the authority-core grant/access functions (previous
// b26f957864d7f730201bf8196bb8c77c85ea79ce46604eb745ba3d535f8f0250); measured by WP validator
// PIN-MEASURE MT164-PIN-MEASURE-20260929 on 179ffc1f.
// MT-164 remediation_v1 re-pin (previous c18095249805f8822a3a23aea6f58d1866522584f097b715c3957e66346af052);
// measured by WP validator PIN-MEASURE 2 on 4d4f7e12.
// MT-166 re-pin (previous 06abcd428ba60a72ad66d7d0f9a9b9b9331dba1c871c791a3078dcbed3a9b998): measured
// by WP validator PIN-MEASURE on e012e80d from one store; the confirming round checks determinism.
// MT-168 PIN-MEASURE PENDING: the catalog carries the changed grant function bodies; value below is
// the e012e80d measurement.
// MT-172 batch-02 CG-25 re-pin (previous 895ff21ea89a4daf09fd7617166bd8500e64ec7a82ae072ba53222c1746e4d99):
// 148 atelier tables; the Atelier DDL helper keeps nested permission/event blocks whole. Measured equal
// by the canonical Mem catalog (two fresh stores) and the full-schema bounded projection (batch-02 i5);
// independent PIN-MEASURE pending.
// MT-172 batch-05 re-pin (previous ecaf7ad9f23bffee0665e125f4c9f518e9f765eb6926d56d20679b0ca541d7bb): the
// Atelier dependency catalog includes protected_resources.external_resource_id (grant-holder branch);
// measured by union-09 (mt138 canonical catalog and HANDSHAKE_ATELIER_SCHEMA_CATALOG_FINGERPRINT_MISMATCH).
// MT-172 batch-06 re-pin (previous 208c8f4ceb7d8a5129baeff62a57478abcac4017b7c8c1a4386277cc12c7d6ed): kernel_event_ledger
// CRDT own-ledger branch; batch-06 p2 mt138 canonical catalog.
// MT-172 batch-07 re-pin (previous 8ffae3cbcf595a2c21aa539feda675b62d241aaacb2dd586db8f33f149e189ba): own-ledger
// workspace binding and CRDT reviewer receipt branch; batch-07 f1 mt138 canonical catalog.
// MT-172 batch-08 re-pin (previous 9b8ebf35f6f9bba81b64714ff8bed36488287c32aebc28c3b8cd42b477f27e12): reviewer
// branch reverted, role-create readback workspace binding; batch-08 f3 mt138 canonical catalog.
// MT-172 R51 re-pin of both values below, PROJECTED, NOT MEASURED: kernel_event_ledger recovery receipt branch. previous bounded
// 144b327aa85f8e8841650f280428eef367a20a92dafb41a4b013099669a9b348, previous production
// b7cf3dd4d1c246a5ff558c83b49745eb73f8a92657ed9d98233dbcee1bf66a67.
// The complete production schema overrides the shared kernel_event_ledger payload
// permissions. MT139 measures this projection after all production modules have loaded.
// MT-172 R52 re-pin, PROJECTED from captured INFO rows and parser output, NOT MEASURED by the engine; previous d5c6ca08a4c2a74e3d900e29eb6d08545d38571fdd662c7643043fc97b5d8565.
// MT-172 R52 re-pin (body of fn::mt109_session_row_live), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous eddb28725e92241c0e0dd35cd13cc2cdefae3fdcadfdf60a9a25b420ef2d35c6.
// MT-172 lanes-10 a delegated login judges its own lineage with the rights of the rule, CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 0313dfc331ca5c167ff37b918f804be69253b7cce2a3d64e7008a6c1d3721ae1.
// Altered checkpoints and repeated designations (MT-172 lanes-17), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 42d943b4b3a0542fee61ad4bb5ffffbdfadada7afc8b12ec10e1fb5605133b66.
const PRODUCTION_ATELIER_CATALOG_SHA256: &str =
    "2c79fb0ab54e1dd7df925283ef36d6d97e4084a6f9d8ee2e994803eaeb8047d3";
// MT-172 R52 re-pin, PROJECTED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 38558bd763c3ff7d879c91ff1ce4f8f8815f84ae0adbf05354f265c49f05f6d0.
// MT-172 R52 re-pin (body of fn::mt109_session_row_live), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous ece924e9bca87ffd107318842510d85c0af4ac00b6197bafb68bb55edebb7ab5.
// MT-172 lanes-10 a delegated login judges its own lineage with the rights of the rule, CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous bbc96713ff87a5af055a546a079a953c7adf9ce53b536389ba8578d3b1606a9c.
// Altered checkpoints and repeated designations (MT-172 lanes-17), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 8519899ceb0fdc18487f4c56b6f61163972aea0403dda3cba3b6574534073be8.
const EXPECTED_ATELIER_CATALOG_SHA256: &str =
    "869e5e8a494e322fc109812d3c3a50bcd99617b47acb92e0409ea7b75b47fc51";
const PENDING_SCHEMA_INFO_SHA256: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";
/// Second allowlisted lineage (MT-142): every store bootstrapped at schema revision 157 before
/// `knowledge_rich_document_title_anchors` existed. These are the exact pre-MT-142 pins of
/// [`GENERATED_SURREALQL_SHA256`] and [`EXPECTED_SCHEMA_INFO_SHA256`]; such stores are upgraded
/// in place by `upgrade_pre_mt142_current` instead of failing closed.
const PRE_MT142_GENERATED_SURREALQL_SHA256: &str =
    "b4bcdbd16ffbbb3d9543f164f4226d3d952c841e80a7bd9c302b82cb15e3d4f9";
const PRE_MT142_SCHEMA_INFO_SHA256: &str =
    "685bc539ddd8864c773bb8bb599768570faa66a4ff17ee7ab24e10d6e2b2db41";
/// Third allowlisted lineage (MT-151): every store bootstrapped at the MT-142 pin, before
/// `loom_blocks.journal_key` / `uq_loom_blocks_journal_key` and `storage_graph_anchors` existed.
/// These are the exact MT-142 pins of [`GENERATED_SURREALQL_SHA256`] and
/// [`EXPECTED_SCHEMA_INFO_SHA256`]; such stores are upgraded in place by
/// `upgrade_pre_mt151_current`. Pre-MT-142 stores receive both upgrades in one transaction.
const PRE_MT151_GENERATED_SURREALQL_SHA256: &str =
    "ecfdca9826223629277a218c7f22a3d6aaabf0714274cf0358cc0ab5a8d562a0";
const PRE_MT151_SCHEMA_INFO_SHA256: &str =
    "e117afdb9a7ff9ded218b29a5741b5fbf2541170f0772e475475114fca42a994";
/// Fourth allowlisted lineage (MT-152): every store bootstrapped at the MT-151 pin, before
/// `fems_workspace_write_anchors` existed. These are the exact MT-151 pins of
/// [`GENERATED_SURREALQL_SHA256`] and [`EXPECTED_SCHEMA_INFO_SHA256`]; such stores are upgraded
/// in place by `upgrade_pre_mt152_current`. Pre-MT-142 and pre-MT-151 stores receive the
/// MT-152 statements inside their own upgrade transaction, because the finalize gate pins the
/// current fingerprint.
const PRE_MT152_GENERATED_SURREALQL_SHA256: &str =
    "a8bb72c7fd73c1a2ea0b9563ee2f0534bd9cd435d153975b61bf6794ff9a598a";
const PRE_MT152_SCHEMA_INFO_SHA256: &str =
    "294530f11ca454f1afba332ac9e70e909ab39cac12ce35ad661daff2fd0ff222";
/// Sixth allowlisted lineage (MT-150): every store bootstrapped at the MT-109 pin, before
/// `loom_edges.event_ledger_event_id` / `idx_loom_edges_event` existed. These are the exact
/// MT-109 pins of [`GENERATED_SURREALQL_SHA256`] and [`EXPECTED_SCHEMA_INFO_SHA256`]; such
/// stores are upgraded in place by `upgrade_pre_mt150_current`. Every older allowlisted
/// lineage receives the MT-150 statements inside its own upgrade transaction, because the
/// finalize gate pins the current fingerprint.
const PRE_MT150_GENERATED_SURREALQL_SHA256: &str =
    "0b9e32329d735477064393a1406825f94aa55db94f6256e3206f02166ae13dc6";
const PRE_MT150_SCHEMA_INFO_SHA256: &str =
    "f58198becbec2c5d922d98ae742596ba603566d53c6c8c5b90447aaf1c9c0384";
/// Seventh allowlisted lineage (MT-141 R9): every store bootstrapped at the MT-150 pin, before
/// the composite "at least one provenance ref" constraint moved from the optional `run_ref`
/// field (where the engine never evaluates an ASSERT for a NONE value, so an all-NONE row was
/// accepted) onto the always-evaluated required `asset_id` field of
/// `atelier_media_source_provenance_ref`. These are the exact MT-150 pins of
/// [`GENERATED_SURREALQL_SHA256`] and [`EXPECTED_SCHEMA_INFO_SHA256`]; such stores are upgraded
/// in place by `upgrade_pre_mt141_current`. Every older allowlisted lineage receives the MT-141
/// statement inside its own upgrade transaction, because the finalize gate pins the current
/// fingerprint.
const PRE_MT141_GENERATED_SURREALQL_SHA256: &str =
    "5cc902f3afe7691b07338a6170a16a35535e6ff40a1c119a4ccc65c3464c7779";
const PRE_MT141_SCHEMA_INFO_SHA256: &str =
    "a4a7ef4c4f92e25186dcb4d0f331d22b150687b4102786d3a9a871028e7e93e7";
/// MT-141 R9 upgrade statement: `DEFINE FIELD OVERWRITE` is idempotent, so re-defining
/// `asset_id` with the composite constraint is the whole delta. Must stay identical to
/// `schema.surql` (proven by `mt141_upgrade_statements_match_schema`). No backfill: every row the
/// product writer produced already carries at least one ref; a pre-existing all-NONE row would
/// be rejected on its next write, which is the constraint's purpose.
const MT141_SAVED_SEARCH_PROJECTION_BLOCK: &str = "\
DEFINE TABLE OVERWRITE atelier_saved_search_retrieval_projection SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE projection_id ON TABLE atelier_saved_search_retrieval_projection TYPE uuid ASSERT ($value = record::id($this.id));
DEFINE FIELD OVERWRITE saved_search_id ON TABLE atelier_saved_search_retrieval_projection TYPE string;
DEFINE FIELD OVERWRITE asset_id ON TABLE atelier_saved_search_retrieval_projection TYPE string;
DEFINE FIELD OVERWRITE content_hash ON TABLE atelier_saved_search_retrieval_projection TYPE string;
DEFINE FIELD OVERWRITE artifact_ref ON TABLE atelier_saved_search_retrieval_projection TYPE string;
DEFINE FIELD OVERWRITE jump_target ON TABLE atelier_saved_search_retrieval_projection TYPE string;
DEFINE FIELD OVERWRITE tags_json ON TABLE atelier_saved_search_retrieval_projection TYPE array DEFAULT [];
DEFINE FIELD OVERWRITE tags_json.* ON TABLE atelier_saved_search_retrieval_projection TYPE any;
DEFINE FIELD OVERWRITE favorite ON TABLE atelier_saved_search_retrieval_projection TYPE bool DEFAULT false;
DEFINE FIELD OVERWRITE rating ON TABLE atelier_saved_search_retrieval_projection TYPE int DEFAULT 0;
DEFINE FIELD OVERWRITE matched_color_hex ON TABLE atelier_saved_search_retrieval_projection TYPE option<string>;
DEFINE FIELD OVERWRITE content_tier ON TABLE atelier_saved_search_retrieval_projection TYPE option<string>;
DEFINE FIELD OVERWRITE view_mode ON TABLE atelier_saved_search_retrieval_projection TYPE 'NSFW' | 'SFW' DEFAULT 'NSFW';
DEFINE FIELD OVERWRITE created_at_utc ON TABLE atelier_saved_search_retrieval_projection TYPE datetime DEFAULT time::now();
DEFINE INDEX OVERWRITE pk_atelier_saved_search_retrieval_projection ON TABLE atelier_saved_search_retrieval_projection FIELDS projection_id UNIQUE;
DEFINE INDEX OVERWRITE uq_atelier_saved_search_retrieval_projection_1 ON TABLE atelier_saved_search_retrieval_projection FIELDS saved_search_id, asset_id UNIQUE;
DEFINE INDEX OVERWRITE idx_atelier_saved_search_retrieval_projection_search ON TABLE atelier_saved_search_retrieval_projection FIELDS saved_search_id;
";
const MT141_PROVENANCE_REF_ASSERT_LINE: &str = "\
DEFINE FIELD OVERWRITE asset_id ON TABLE atelier_media_source_provenance_ref TYPE record<atelier_media_asset> ASSERT (record::exists($value)) AND (record::id($value) = record::id($this.id)) AND ($this.source_url_ref != NONE OR $this.source_path_ref != NONE OR $this.source_note_ref != NONE OR $this.contact_sheet_ref != NONE OR $this.task_ref != NONE OR $this.run_ref != NONE) REFERENCE ON DELETE CASCADE;
";
/// MT-141 V2-R2 (validation_v2 V2-F02) lineage additions, each a `DEFINE FIELD OVERWRITE`
/// (idempotent, no backfill). Every line must stay identical to `schema.surql` (proven by
/// `mt141_upgrade_statements_match_schema`).
///
/// * `loom_blocks.pin_order` loses the `>= 0` ASSERT the port introduced: the storage contract
///   (`set_loom_block_pin_order(Option<i32>)`, MT-183) is a signed user-controlled ordinal and
///   "move to front" is written as a negative ordinal; the Master Spec is silent on the domain,
///   so the pre-port product behaviour is the authority and the ASSERT was the drift.
/// * `knowledge_quick_switcher_recents.{source_kind,result_kind}` are widened to the product's
///   typed `LoomSearchSourceKind` / `LoomSearchResultKind` unions (`storage/loom.rs`); the
///   schema literal unions were a stale subset and rejected `file` / `wiki_page` recents.
/// * `knowledge_crdt_ai_edit_proposals.{applied_update_id,applied_update_sha256}` are the
///   authority-hardening #5 binding columns the writer (`bind_applied_ai_edit_update`) sets and
///   the reader projects; they were lost in the port. The sha256 ASSERT is the former 0192
///   CHECK backstop: a bound hash must equal the approved `diff_sha256`.
const MT141_LOOM_PIN_ORDER_LINE: &str = "\
DEFINE FIELD OVERWRITE pin_order ON TABLE loom_blocks TYPE option<int>;
";
const MT141_QUICK_SWITCHER_SOURCE_KIND_LINE: &str = "\
DEFINE FIELD OVERWRITE source_kind ON TABLE knowledge_quick_switcher_recents TYPE 'loom_block' | 'file' | 'tag_hub' | 'document' | 'symbol' | 'work_packet' | 'micro_task' | 'user_manual_page' | 'wiki_page';
";
const MT141_QUICK_SWITCHER_RESULT_KIND_LINE: &str = "\
DEFINE FIELD OVERWRITE result_kind ON TABLE knowledge_quick_switcher_recents TYPE 'loom_block' | 'knowledge_entity' | 'user_manual_page' | 'wiki_page';
";
/// MT-027 (migration 0362, lost in the port): unpublished block-view audit intent must survive
/// block deletion, so the outbox row's `block_id` is a plain record link with no existence
/// assertion and no cascading reference.
const MT141_BLOCK_VIEW_OUTBOX_BLOCK_LINE: &str = "\
DEFINE FIELD OVERWRITE block_id ON TABLE loom_block_view_fr_outbox TYPE record<loom_blocks>;
";
const MT141_AI_EDIT_APPLIED_BINDING_LINES: &str = "\
DEFINE FIELD OVERWRITE applied_update_id ON TABLE knowledge_crdt_ai_edit_proposals TYPE option<string> ASSERT $value = NONE OR string::trim($value) != '';
DEFINE FIELD OVERWRITE applied_update_sha256 ON TABLE knowledge_crdt_ai_edit_proposals TYPE option<string> ASSERT $value = NONE OR ($value = $this.diff_sha256 AND $this.applied_update_id != NONE);
";
/// The complete MT-141 lineage delta: the provenance-ref `asset_id` line, the saved-search
/// retrieval projection block, and the V2-R2 field definitions.
fn mt141_upgrade_statements() -> String {
    format!(
        "{MT141_PROVENANCE_REF_ASSERT_LINE}{MT141_SAVED_SEARCH_PROJECTION_BLOCK}\
{MT141_LOOM_PIN_ORDER_LINE}{MT141_QUICK_SWITCHER_SOURCE_KIND_LINE}\
{MT141_QUICK_SWITCHER_RESULT_KIND_LINE}{MT141_BLOCK_VIEW_OUTBOX_BLOCK_LINE}\
{MT141_AI_EDIT_APPLIED_BINDING_LINES}"
    )
}
/// MT-150 upgrade statements: the durable EventLedger receipt binding on `loom_edges`, so a
/// tag/mention edge create or delete carries the same atomic receipt linkage as `loom_blocks`
/// and `loom_folders`. Applied with the state update in one transaction on top of every
/// allowlisted predecessor lineage. Both statements must stay identical to `schema.surql`
/// (proven by `mt150_upgrade_statements_match_schema`). No backfill: edges written before the
/// field existed keep `NONE` (the field is optional, exactly like `loom_blocks`).
const MT150_LOOM_EDGE_RECEIPT_UPGRADE_STATEMENTS: &str = "\
DEFINE FIELD OVERWRITE event_ledger_event_id ON TABLE loom_edges TYPE option<record<kernel_event_ledger>> ASSERT $value = NONE OR record::exists($value) REFERENCE ON DELETE REJECT;
DEFINE INDEX OVERWRITE idx_loom_edges_event ON TABLE loom_edges FIELDS event_ledger_event_id;
";
/// MT-152 upgrade statements, applied with the state update in one transaction on top of every
/// allowlisted predecessor lineage. Every DDL statement must stay identical to `schema.surql`
/// (proven by `mt152_upgrade_statements_match_schema`). No backfill: the anchor rows are
/// created lazily by the first FEMS write or workspace delete per workspace.
const MT152_FEMS_WRITE_ANCHOR_UPGRADE_STATEMENTS: &str = "\
DEFINE TABLE OVERWRITE fems_workspace_write_anchors SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE anchor_key ON TABLE fems_workspace_write_anchors TYPE string ASSERT $value = record::id($this.id);
DEFINE FIELD OVERWRITE workspace_key ON TABLE fems_workspace_write_anchors TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE claim_nonce ON TABLE fems_workspace_write_anchors TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE updated_at ON TABLE fems_workspace_write_anchors TYPE datetime DEFAULT time::now();
DEFINE INDEX OVERWRITE pk_fems_workspace_write_anchors ON TABLE fems_workspace_write_anchors FIELDS anchor_key UNIQUE;
";
/// MT-152 (I-152-2 sweep finding): the stored `loom_folders.sibling_key` discriminator.
/// `uq_loom_folders_sibling_name` never rejected a duplicate ROOT name because the pinned
/// engine skips uniqueness for any tuple containing NONE
/// (`surrealdb-core-3.2.0/src/idx/index.rs:190-197`); MT-151's audit recorded that index as
/// covering the invariant. Phase one (own transaction, MT-151 `journal_key` pattern): define the
/// field, then `backfill_mt152_folder_sibling_keys` writes every existing row's key and
/// disambiguates pre-existing root duplicates with a stable `#dup<n>` suffix so an operator
/// store upgrades instead of failing at the index build; phase two builds the UNIQUE index in
/// the DDL transaction. Both statements must stay identical to `schema.surql` (proven by
/// `mt152_folder_sibling_key_statements_match_schema`).
const MT152_LOOM_FOLDER_SIBLING_KEY_FIELD_STATEMENTS: &str = "\
DEFINE FIELD OVERWRITE sibling_key ON TABLE loom_folders TYPE string ASSERT string::trim($value) != '';
";
const MT152_LOOM_FOLDER_SIBLING_KEY_INDEX_STATEMENTS: &str = "\
DEFINE INDEX OVERWRITE uq_loom_folders_sibling_key ON TABLE loom_folders FIELDS sibling_key UNIQUE;
";
/// First MT-151 upgrade phase, committed in its OWN transaction before the DDL transaction:
/// defines the computed `journal_key` and rewrites every existing journal block so the key is
/// materialised and COMMITTED before `uq_loom_blocks_journal_key` is built. The pinned engine
/// builds every `DEFINE INDEX` through its `IndexBuilder` in separate transactions
/// (`surrealdb-core-3.2.0/src/expr/statements/define/index.rs:235`,
/// `kvs/index/builder.rs:864-887`), so a backfill inside the same transaction as the index is
/// invisible to the build and pre-existing journal rows would stay unprotected (observed run
/// `mt142-LIB-20260911T125838Z`). Idempotent: re-running it after a crash is harmless.
const MT151_JOURNAL_KEY_MATERIALISE_STATEMENTS: &str = "\
DEFINE FIELD OVERWRITE journal_key ON TABLE loom_blocks TYPE option<string>
    VALUE IF $this.content_type = 'journal' AND $this.journal_date != NONE {
        type::string($this.workspace_id) + '|' + $this.journal_date
    } ELSE {
        NONE
    };
UPDATE loom_blocks SET updated_at = updated_at WHERE content_type = 'journal' AND journal_date != NONE RETURN NONE;
";
/// Second MT-151 upgrade phase, applied with the state update in one transaction on top of
/// every allowlisted predecessor lineage. Every DDL statement here and in
/// [`MT151_JOURNAL_KEY_MATERIALISE_STATEMENTS`] must stay identical to `schema.surql` (proven
/// by `mt151_upgrade_statements_match_schema`). A store that already holds two journal blocks
/// for one (workspace, date) fails closed at the index build rather than keeping an invariant
/// the index cannot honour.
const MT151_JOURNAL_KEY_AND_GRAPH_ANCHOR_UPGRADE_STATEMENTS: &str = "\
DEFINE INDEX OVERWRITE uq_loom_blocks_journal_key ON TABLE loom_blocks FIELDS journal_key UNIQUE;
DEFINE TABLE OVERWRITE storage_graph_anchors SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE anchor_key ON TABLE storage_graph_anchors TYPE string ASSERT $value = record::id($this.id);
DEFINE FIELD OVERWRITE graph_kind ON TABLE storage_graph_anchors TYPE 'loom_folder_tree' | 'work_packet_dependencies';
DEFINE FIELD OVERWRITE scope_key ON TABLE storage_graph_anchors TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE version ON TABLE storage_graph_anchors TYPE int ASSERT $value >= 1;
DEFINE FIELD OVERWRITE updated_at ON TABLE storage_graph_anchors TYPE datetime DEFAULT time::now();
DEFINE INDEX OVERWRITE pk_storage_graph_anchors ON TABLE storage_graph_anchors FIELDS anchor_key UNIQUE;
";
/// DDL and registry row MT-142 adds on top of both allowlisted predecessor lineages. Every DDL
/// line must stay byte-identical to the `knowledge_rich_document_title_anchors` block in
/// `schema.surql` (proven by `mt142_title_anchor_upgrade_statements_match_schema`).
const MT142_TITLE_ANCHOR_UPGRADE_STATEMENTS: &str = "\
DEFINE TABLE OVERWRITE knowledge_rich_document_title_anchors SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE anchor_key ON TABLE knowledge_rich_document_title_anchors TYPE string ASSERT $value = record::id($this.id);
DEFINE FIELD OVERWRITE workspace_id ON TABLE knowledge_rich_document_title_anchors TYPE record<workspaces> ASSERT record::exists($value) REFERENCE ON DELETE CASCADE;
DEFINE FIELD OVERWRITE title_key ON TABLE knowledge_rich_document_title_anchors TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE last_rich_document_id ON TABLE knowledge_rich_document_title_anchors TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE claim_nonce ON TABLE knowledge_rich_document_title_anchors TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE created_at ON TABLE knowledge_rich_document_title_anchors TYPE datetime DEFAULT time::now();
DEFINE FIELD OVERWRITE updated_at ON TABLE knowledge_rich_document_title_anchors TYPE datetime DEFAULT time::now();
DEFINE INDEX OVERWRITE pk_knowledge_rich_document_title_anchors ON TABLE knowledge_rich_document_title_anchors FIELDS anchor_key UNIQUE;
DEFINE INDEX OVERWRITE uq_knowledge_rich_document_title_anchors_identity ON TABLE knowledge_rich_document_title_anchors FIELDS workspace_id, title_key UNIQUE;
CREATE ONLY knowledge_schema_registry:rich_document_title_anchors CONTENT {
    family_key: 'rich_document_title_anchors',
    table_name: 'knowledge_rich_document_title_anchors',
    record_family: 'Support',
    authority_class: 'support',
    schema_source: $schema_source,
    wp_id: 'WP-KERNEL-012',
    mt_id: 'MT-142'
};
";

const SCHEMA: &str = include_str!("schema.surql");
const PRE_MT109_GENERATED_SURREALQL_SHA256: &str =
    "46eac57c4ac3e39acc9d18ac0a43fc62ec01461e8cf3b70b7e2711de2a59da10";
const PRE_MT109_AUTHORITY_INFO_SHA256: &str =
    "8803fbcc07ae64c671d6ecdc206f5a48efdf4d536444ff011d0db66d023672ca";
const PRE_MT109_SCHEMA_INFO_SHA256: &str =
    "bb515db9b0f18c4bc8b7c26cf0773cb9dbe5bb4343ba02bc9ea32218cfddd39d";
const KNOWLEDGE_SCHEMA_REGISTRY_SEED: &str = include_str!("knowledge_schema_registry_seed.surql");
const DECLARATIVE_SCHEMA_CATALOG_DOMAIN: &[u8] =
    b"handshake.surreal.declarative-schema-catalog.v1\0";
const PREDECESSOR_KNOWLEDGE_REGISTRY_DOMAIN: &[u8] =
    b"handshake.surreal.predecessor-knowledge-schema-registry.v1\0";
/// Byte-exact SurrealQL projection of the 61 registry tuples independently extracted from the
/// deleted Git migration objects. It is compatibility data only; no deleted file is opened or
/// executed. The current-only 0343 registry row is intentionally absent and added by upgrade.
const PREDECESSOR_KNOWLEDGE_SCHEMA_REGISTRY_SEED: &str = r#"
BEGIN TRANSACTION;
FOR $registry IN [
    ['claim_conflicts', 'knowledge_claim_conflicts', 'KnowledgeClaim', 'authority', '0137_knowledge_claims.sql', 'WP-KERNEL-009', 'MT-056'],
    ['claim_spans', 'knowledge_claim_spans', 'KnowledgeClaim', 'authority', '0137_knowledge_claims.sql', 'WP-KERNEL-009', 'MT-056'],
    ['claims', 'knowledge_claims', 'KnowledgeClaim', 'authority', '0137_knowledge_claims.sql', 'WP-KERNEL-009', 'MT-056'],
    ['code_files', 'knowledge_code_files', 'KnowledgeSource', 'support', '0170_knowledge_code_files.sql', 'WP-KERNEL-009', 'MT-107'],
    ['code_repair_queue', 'knowledge_code_repair_queue', 'KnowledgeSource', 'support', '0230_knowledge_code_repair_queue.sql', 'WP-KERNEL-009', 'MT-108'],
    ['code_scip_imports', 'knowledge_code_scip_imports', 'KnowledgeEdge', 'support', '0171_knowledge_code_scip_imports.sql', 'WP-KERNEL-009', 'MT-105'],
    ['context_bundle_items', 'knowledge_context_bundle_items', 'Support', 'authority', '0141_knowledge_context_bundles.sql', 'WP-KERNEL-009', 'MT-060'],
    ['context_bundles', 'knowledge_context_bundles', 'Support', 'authority', '0141_knowledge_context_bundles.sql', 'WP-KERNEL-009', 'MT-060'],
    ['crdt_agent_lane_leases', 'knowledge_crdt_agent_lane_leases', 'AgentLaneLease', 'support', '0151_knowledge_crdt_agent_lane_leases.sql', 'WP-KERNEL-009', 'MT-076'],
    ['crdt_ai_edit_proposals', 'knowledge_crdt_ai_edit_proposals', 'AiEditProposal', 'support', '0154_knowledge_crdt_ai_edit_proposals.sql', 'WP-KERNEL-009', 'MT-074'],
    ['crdt_denial_receipts', 'knowledge_crdt_denial_receipts', 'CrdtDenialReceipt', 'support', '0150_knowledge_crdt_denial_receipts.sql', 'WP-KERNEL-009', 'MT-070'],
    ['crdt_graph_proposals', 'knowledge_crdt_graph_proposals', 'GraphMutationProposal', 'support', '0152_knowledge_crdt_graph_proposals.sql', 'WP-KERNEL-009', 'MT-068'],
    ['crdt_promoted_facts', 'knowledge_crdt_promoted_facts', 'KnowledgeClaim', 'authority', '0153_knowledge_crdt_promoted_facts.sql', 'WP-KERNEL-009', 'MT-069'],
    ['crdt_recovery_receipts', 'knowledge_crdt_recovery_receipts', 'CrdtRecoveryReceipt', 'support', '0155_knowledge_crdt_swarm_checkpoints.sql', 'WP-KERNEL-009', 'MT-079'],
    ['crdt_swarm_checkpoints', 'knowledge_crdt_swarm_checkpoints', 'SwarmCheckpoint', 'support', '0155_knowledge_crdt_swarm_checkpoints.sql', 'WP-KERNEL-009', 'MT-079'],
    ['debug_breakpoints', 'knowledge_debug_breakpoints', 'DebugBreakpoints', 'support', '0331_debug_breakpoints.sql', 'WP-KERNEL-009', 'MT-254'],
    ['document_backlinks', 'knowledge_document_backlinks', 'KnowledgeEdge', 'authority', '0282_knowledge_document_backlinks.sql', 'WP-KERNEL-009', 'MT-155'],
    ['document_embeds', 'knowledge_document_embeds', 'RichDocument', 'authority', '0281_knowledge_document_embeds.sql', 'WP-KERNEL-009', 'MT-152'],
    ['edge_spans', 'knowledge_edge_spans', 'KnowledgeEdge', 'authority', '0136_knowledge_edges.sql', 'WP-KERNEL-009', 'MT-054'],
    ['edges', 'knowledge_edges', 'KnowledgeEdge', 'authority', '0136_knowledge_edges.sql', 'WP-KERNEL-009', 'MT-054'],
    ['editor_code_nodes', 'knowledge_editor_code_nodes', 'EditorCodeNode', 'authority', '0140_knowledge_rich_documents.sql', 'WP-KERNEL-009', 'MT-059'],
    ['entities', 'knowledge_entities', 'KnowledgeEntity', 'authority', '0135_knowledge_entities.sql', 'WP-KERNEL-009', 'MT-053'],
    ['entity_spans', 'knowledge_entity_spans', 'KnowledgeEntity', 'authority', '0135_knowledge_entities.sql', 'WP-KERNEL-009', 'MT-053'],
    ['idempotency_keys', 'knowledge_idempotency_keys', 'Support', 'support', '0142_knowledge_idempotency_keys.sql', 'WP-KERNEL-009', 'MT-062'],
    ['index_runs', 'knowledge_index_runs', 'Support', 'authority', '0133_knowledge_index_runs.sql', 'WP-KERNEL-009', 'MT-052'],
    ['ingestion_kind_registry', 'knowledge_ingestion_kind_registry', 'KnowledgeSource', 'projection', '0161_knowledge_ingestion_kind_registry.sql', 'WP-KERNEL-009', 'MT-082'],
    ['ingestion_policy_decisions', 'knowledge_ingestion_policy_decisions', 'KnowledgeSource', 'support', '0160_knowledge_ingestion_policies.sql', 'WP-KERNEL-009', 'MT-081'],
    ['ingestion_receipts', 'knowledge_ingestion_receipts', 'KnowledgeSource', 'authority', '0162_knowledge_ingestion_receipts.sql', 'WP-KERNEL-009', 'MT-085'],
    ['ingestion_repair_queue', 'knowledge_ingestion_repair_queue', 'KnowledgeSource', 'authority', '0164_knowledge_ingestion_repair_queue.sql', 'WP-KERNEL-009', 'MT-094'],
    ['ingestion_root_policies', 'knowledge_ingestion_root_policies', 'KnowledgeSource', 'authority', '0160_knowledge_ingestion_policies.sql', 'WP-KERNEL-009', 'MT-081'],
    ['ingestion_spans', 'knowledge_ingestion_spans', 'KnowledgeSpan', 'authority', '0163_knowledge_ingestion_spans.sql', 'WP-KERNEL-009', 'MT-087'],
    ['memory_bridge_decisions', 'knowledge_memory_bridge_decisions', 'BridgeEdgeJob', 'authority', '0243_knowledge_memory_bridge_edges.sql', 'WP-KERNEL-009', 'MT-124'],
    ['memory_conflict_detection_findings', 'knowledge_memory_conflict_detection_findings', 'ConflictDetectionJob', 'authority', '0242_knowledge_memory_conflict_jobs.sql', 'WP-KERNEL-009', 'MT-122'],
    ['memory_conflict_detection_jobs', 'knowledge_memory_conflict_detection_jobs', 'ConflictDetectionJob', 'authority', '0242_knowledge_memory_conflict_jobs.sql', 'WP-KERNEL-009', 'MT-122'],
    ['memory_conflict_resolution_jobs', 'knowledge_memory_conflict_resolution_jobs', 'ConflictResolutionJob', 'authority', '0242_knowledge_memory_conflict_jobs.sql', 'WP-KERNEL-009', 'MT-123'],
    ['memory_facts', 'knowledge_memory_facts', 'MemoryFact', 'authority', '0241_knowledge_memory_facts.sql', 'WP-KERNEL-009', 'MT-114'],
    ['memory_ontology_aliases', 'knowledge_memory_ontology_aliases', 'MemoryOntology', 'authority', '0240_knowledge_memory_ontology.sql', 'WP-KERNEL-009', 'MT-113'],
    ['memory_ontology_terms', 'knowledge_memory_ontology_terms', 'MemoryOntology', 'authority', '0240_knowledge_memory_ontology.sql', 'WP-KERNEL-009', 'MT-113'],
    ['memory_passages', 'knowledge_memory_passages', 'MemoryPassage', 'authority', '0138_knowledge_memory_passages.sql', 'WP-KERNEL-009', 'MT-057'],
    ['parallel_indexing_lease_queue', 'knowledge_parallel_indexing_lease_queue', 'IndexingLease', 'support', '0311_parallel_swarm_state_recovery.sql', 'WP-KERNEL-009', 'MT-216'],
    ['parallel_swarm_checkpoints', 'knowledge_agent_state_recovery_checkpoints', 'SwarmCheckpoint', 'support', '0311_parallel_swarm_state_recovery.sql', 'WP-KERNEL-009', 'MT-213'],
    ['parallel_swarm_claims', 'knowledge_agent_worktree_claims', 'SwarmClaim', 'support', '0311_parallel_swarm_state_recovery.sql', 'WP-KERNEL-009', 'MT-210'],
    ['parallel_swarm_cloud_assistance_receipts', 'knowledge_agent_cloud_assistance_receipts', 'SwarmCloudAssistanceReceipt', 'support', '0314_parallel_swarm_cloud_assistance_receipts.sql', 'WP-KERNEL-009', 'MT-221'],
    ['parallel_swarm_handoffs', 'knowledge_agent_role_mailbox_handoffs', 'SwarmHandoff', 'support', '0311_parallel_swarm_state_recovery.sql', 'WP-KERNEL-009', 'MT-211'],
    ['parallel_swarm_quiet_background_work', 'knowledge_agent_quiet_background_work', 'SwarmQuietBackgroundWork', 'support', '0313_parallel_swarm_quiet_background_work.sql', 'WP-KERNEL-009', 'MT-219'],
    ['parallel_swarm_recovery_receipts', 'knowledge_agent_recovery_receipts', 'SwarmRecoveryReceipt', 'support', '0311_parallel_swarm_state_recovery.sql', 'WP-KERNEL-009', 'MT-214'],
    ['passage_evidence', 'knowledge_passage_evidence', 'MemoryPassage', 'authority', '0138_knowledge_memory_passages.sql', 'WP-KERNEL-009', 'MT-057'],
    ['quick_switcher_recents', 'knowledge_quick_switcher_recents', 'QuickSwitcherRecent', 'support', '0322_quick_switcher_recents.sql', 'WP-KERNEL-009', 'MT-256'],
    ['retrieval_traces', 'knowledge_retrieval_traces', 'RetrievalTrace', 'authority', '0141_knowledge_context_bundles.sql', 'WP-KERNEL-009', 'MT-060'],
    ['rich_document_drafts', 'knowledge_rich_document_drafts', 'RichDocumentDraftRecovery', 'support', '0328_rich_document_draft_recovery.sql', 'WP-KERNEL-009', 'MT-255'],
    ['rich_document_versions', 'knowledge_rich_document_versions', 'RichDocument', 'authority', '0140_knowledge_rich_documents.sql', 'WP-KERNEL-009', 'MT-059'],
    ['rich_documents', 'knowledge_rich_documents', 'RichDocument', 'authority', '0140_knowledge_rich_documents.sql', 'WP-KERNEL-009', 'MT-059'],
    ['schema_registry', 'knowledge_schema_registry', 'Support', 'support', '0130_knowledge_schema_namespace.sql', 'WP-KERNEL-009', 'MT-049'],
    ['semantic_catalog_entries', 'knowledge_semantic_catalog_entries', 'Support', 'authority', '0260_knowledge_semantic_catalog.sql', 'WP-KERNEL-009', 'MT-140'],
    ['source_roots', 'knowledge_source_roots', 'KnowledgeSource', 'authority', '0131_knowledge_source_roots.sql', 'WP-KERNEL-009', 'MT-050'],
    ['sources', 'knowledge_sources', 'KnowledgeSource', 'authority', '0132_knowledge_sources.sql', 'WP-KERNEL-009', 'MT-051'],
    ['spans', 'knowledge_spans', 'KnowledgeSpan', 'authority', '0134_knowledge_spans.sql', 'WP-KERNEL-009', 'MT-055'],
    ['wiki_projections', 'knowledge_wiki_projections', 'Projection', 'projection', '0139_knowledge_wiki_projections.sql', 'WP-KERNEL-009', 'MT-058'],
    ['workbench_layout_state', 'knowledge_workbench_layout_states', 'WorkbenchLayoutState', 'support', '0323_workbench_layout_state.sql', 'WP-KERNEL-009', 'MT-246'],
    ['workspace_search_bookmark_state', 'knowledge_workspace_search_bookmark_states', 'WorkspaceSearchBookmarkState', 'support', '0330_workspace_search_bookmark_state.sql', 'WP-KERNEL-009', 'MT-258'],
    ['workspace_settings_state', 'knowledge_workspace_settings_states', 'WorkspaceSettingsState', 'support', '0327_workspace_settings_state.sql', 'WP-KERNEL-009', 'MT-248'],
] {
    CREATE type::record('knowledge_schema_registry', $registry[0]) CONTENT {
        family_key: $registry[0], table_name: $registry[1], record_family: $registry[2],
        authority_class: $registry[3], migration_file: $registry[4],
        wp_id: $registry[5], mt_id: $registry[6]
    };
};
COMMIT TRANSACTION;
"#;
const BOOTSTRAP_STATE_TABLE: &str = "handshake_schema_state";
const BOOTSTRAP_STATE_ID: &str = "handshake_schema_state:primary";
const ATELIER_CATALOG_INFO_CONCURRENCY: usize = 8;
const ATELIER_REQUIRED_SEQUENCES: [&str; 2] =
    ["atelier_pose_context_state_seq", "kernel_event_sequence"];
const DATABASE_STRUCTURE_CATEGORIES: [&str; 12] = [
    "accesses",
    "analyzers",
    "apis",
    "buckets",
    "configs",
    "functions",
    "models",
    "modules",
    "params",
    "sequences",
    "tables",
    "users",
];
// MT-142 re-pin: +1 table (knowledge_rich_document_title_anchors), +7 fields,
// +2 indexes (pk + uq), +1 REFERENCE field, +1 record-id alias assertion.
// MT-151 re-pin: +1 table (storage_graph_anchors: +5 fields, +1 pk index, +1 record-id
// alias assertion) and loom_blocks.journal_key (+1 field, +1 uq index); no REFERENCE field.
// MT-152 re-pin: +1 table (fems_workspace_write_anchors: +4 fields, +1 pk index, +1 record-id
// alias assertion); no REFERENCE field.
// MT-150 re-pin: loom_edges.event_ledger_event_id (+1 field, +1 REFERENCE field, +1 explicit
// record::exists assertion) and idx_loom_edges_event (+1 named index); no new table.
const TABLE_DEFINITION_COUNT: usize = 323;
// MT-141 V2-R2 re-pin: +2 fields (knowledge_crdt_ai_edit_proposals.applied_update_id /
// applied_update_sha256); pin_order and the quick-switcher kind unions changed in place.
// MT-158 re-pin: +2 fields (mt_iterations.owner_account_id, dependencies.owner_account_id; D-154-3
// extension).
// Revision 173: +9 (who made a workspace claim), +2 (automatic saves of a note), +1 (whose layout it is),
// +79 (MT-225).
const SOURCE_FIELD_DEFINITION_COUNT: usize = 3832;
const FLEXIBLE_WILDCARD_FIELD_DEFINITION_COUNT: usize = 253;
const FLEXIBLE_FIELD_DEFINITION_COUNT: usize = 194;
const INTENTIONAL_UNION_ANY_FIELD_DEFINITIONS: [&str; 2] = [
    "DEFINE FIELD OVERWRITE capability_grants ON TABLE atelier_transcript_receipt TYPE any DEFAULT [];",
    "DEFINE FIELD OVERWRITE decisions ON TABLE knowledge_retrieval_traces TYPE any DEFAULT [];",
];
const AUTHORED_FIELD_DEFINITION_COUNT: usize =
    SOURCE_FIELD_DEFINITION_COUNT + FLEXIBLE_WILDCARD_FIELD_DEFINITION_COUNT;
// SurrealDB 3.2 reuses an existing (table, field path) for a collection subtype.
// The canonical 64 generated identities include one already authored wildcard:
// authenticated_sessions.delegation_grant_edges.*. Only 63 add catalog fields.
// Independent166 INFO remains unmeasured.
const ENGINE_GENERATED_COLLECTION_SUBTYPE_FIELD_COUNT: usize = 63;
const FIELD_DEFINITION_COUNT: usize =
    AUTHORED_FIELD_DEFINITION_COUNT + ENGINE_GENERATED_COLLECTION_SUBTYPE_FIELD_COUNT;
// MT-168: +1 index (protected_resources_parent_idx). Revision 173: +2 (idx_knowledge_sources_rich_document,
// resource_grants_resource_idx), +30 (MT-225).
const INDEX_DEFINITION_COUNT: usize = 895;
const EVENT_DEFINITION_COUNT: usize = 50;
const VIEW_DEFINITION_COUNT: usize = 2;
const SEQUENCE_DEFINITION_COUNT: usize = 2;
const ACCESS_DEFINITION_COUNT: usize = 6;
// MT-158 re-pin: +1 function (fn::mt158_dependency_graph_scope).
// MT-159: +2 functions (fn::mt159_locus_key_id, fn::mt159_locus_key_is_own).
// MT-166: +1 function (fn::mt166_resource_select_grant).
// DX-172-ACTOR-KIND-MAP-01: +1 function (fn::wp012_kernel_actor_kind).
// MT-172 batch-05: +2 (fn::wp012_model_lane_linked_ledger_read, fn::wp012_resource_grant_holder_read).
// MT-172 batch-06: +1 (fn::wp012_model_lane_crdt_own_ledger_read).
// MT-172 batch-07: +1 (fn::wp012_model_lane_crdt_reviewer_receipt_read); batch-08: -1 (reverted, host-lead batch-08 decision 1).
// MT-172 round 52: +1 (fn::wp012_search_block_read), +6 for the registration of a running crash watcher,
// +6 for the import of the report of an ended one.
// Revision 173: +6 (fn::mt154_workflow_event, fn::mt064_own_proposal_read, fn::mt167_module_node, fn::mt154_claim_origin,
// fn::mt154_claim_receipt, fn::mt154_workspace_claim).
const FUNCTION_DEFINITION_COUNT: usize = 187;
const SOURCE_TABLE_COUNT: usize = 320;
const SOURCE_VIEW_COUNT: usize = 2;
const SOURCE_NAMED_INDEX_COUNT: usize = 623;
const SURREAL_PRIMARY_KEY_INDEX_COUNT: usize = 271;
const SURREAL_BOOTSTRAP_STATE_TABLE_COUNT: usize = 1;
const SURREAL_BOOTSTRAP_STATE_INDEX_COUNT: usize = 1;
// MT-141 V2-R2: loom_block_view_fr_outbox.block_id lost its cascading REFERENCE (MT-027 0362).
// 407: DDL (non-comment) REFERENCE clauses in schema.surql at 0cfbff64 and after; the pinned 406
// predated one added REFERENCE field (kb-c5 static count, 2026-09-24).
const EXPLICIT_REFERENCE_EXISTENCE_ASSERTION_COUNT: usize = 419;
const RECORD_ID_ALIAS_ASSERTION_COUNT: usize = 252;

static BOOTSTRAP_MUTEX: Mutex<()> = Mutex::const_new(());

/// Applies the canonical Atelier schema projection, together with the shared
/// EventLedger table and sequence that every Atelier mutation writes.
///
/// The projection is selected mechanically from the same compiled
/// `schema.surql` consumed by [`bootstrap_schema`]. It is a bounded production
/// bootstrap component, not a hand-maintained test schema. The shared bootstrap
/// mutex covers inspection and mutation, and the DDL is one transaction, so a
/// concurrent caller or failed statement cannot strand a partial projection.
/// Returns `true` only when this call installed the projection.
pub async fn bootstrap_atelier_schema(
    storage: &SurrealStorage,
) -> Result<bool, SurrealStorageError> {
    let _bootstrap_guard = BOOTSTRAP_MUTEX.lock().await;
    let ddl = atelier_schema_ddl();
    let expected = atelier_expected_catalog();
    storage
        .with_admin_operation(move |database| {
            Box::pin(async move {
                let present = atelier_table_definitions(&database).await?;
                let expected_atelier_tables = expected
                    .keys()
                    .filter(|table| table.starts_with("atelier_"))
                    .cloned()
                    .collect::<BTreeSet<_>>();
                let present_atelier_tables = present
                    .keys()
                    .filter(|table| table.starts_with("atelier_"))
                    .cloned()
                    .collect::<BTreeSet<_>>();

                let pin = if present.contains_key(BOOTSTRAP_STATE_TABLE) {
                    if present_atelier_tables.is_empty() {
                        return fail_closed(&database, "HANDSHAKE_ATELIER_SCHEMA_MISSING".into()).await;
                    }
                    atelier_pin_for_existing_schema(&database).await?
                } else {
                    EXPECTED_ATELIER_CATALOG_SHA256
                };
                if present_atelier_tables.is_empty() {
                    database
                        .query(format!(
                            "BEGIN TRANSACTION;\n{ddl}\nCOMMIT TRANSACTION;\n"
                        ))
                        .await?;
                    verify_atelier_catalog(&database, &expected, pin).await?;
                    return Ok(true);
                }

                if present_atelier_tables != expected_atelier_tables {
                    return fail_closed(
                        &database,
                        format!(
                            "HANDSHAKE_ATELIER_SCHEMA_PARTIAL: expected={} present={} first_missing={} first_unexpected={}",
                            expected_atelier_tables.len(),
                            present_atelier_tables.len(),
                            expected_atelier_tables
                                .difference(&present_atelier_tables)
                                .next()
                                .map(String::as_str)
                                .unwrap_or("none"),
                            present_atelier_tables
                                .difference(&expected_atelier_tables)
                                .next()
                                .map(String::as_str)
                                .unwrap_or("none")
                        ),
                    )
                    .await;
                }

                verify_atelier_catalog(&database, &expected, pin).await?;
                Ok(false)
            })
        })
        .await
}

#[derive(Debug, Default, PartialEq, Eq)]
struct AtelierTableDefinition {
    schemafull: bool,
    kind: String,
    is_view: bool,
}

#[derive(Debug, Default)]
struct ExpectedAtelierTable {
    definition: AtelierTableDefinition,
    fields: BTreeSet<String>,
    indexes: BTreeSet<String>,
    events: BTreeSet<String>,
}

fn atelier_expected_catalog() -> BTreeMap<String, ExpectedAtelierTable> {
    let mut catalog: BTreeMap<String, ExpectedAtelierTable> = BTreeMap::new();
    for line in atelier_schema_ddl().lines().map(str::trim_start) {
        if let Some(rest) = line.strip_prefix("DEFINE TABLE OVERWRITE ") {
            let table = rest.split_ascii_whitespace().next().unwrap_or_default();
            if !table.is_empty() {
                let expected = catalog.entry(table.to_owned()).or_default();
                expected.definition = AtelierTableDefinition {
                    schemafull: line.contains(" SCHEMAFULL"),
                    kind: if line.contains(" TYPE NORMAL") {
                        "NORMAL"
                    } else if line.contains(" TYPE RELATION") {
                        "RELATION"
                    } else if line.contains(" TYPE ANY") {
                        "ANY"
                    } else {
                        "NORMAL"
                    }
                    .to_owned(),
                    is_view: line.ends_with(" AS") || line.contains(" AS "),
                };
            }
            continue;
        }

        let (kind, rest) = if let Some(rest) = line.strip_prefix("DEFINE FIELD OVERWRITE ") {
            ("field", rest)
        } else if let Some(rest) = line.strip_prefix("DEFINE INDEX OVERWRITE ") {
            ("index", rest)
        } else if let Some(rest) = line.strip_prefix("DEFINE EVENT OVERWRITE ") {
            ("event", rest)
        } else {
            continue;
        };
        let Some((name, table_tail)) = rest.split_once(" ON TABLE ") else {
            continue;
        };
        let table = table_tail
            .split_ascii_whitespace()
            .next()
            .unwrap_or_default()
            .trim_matches('`');
        let expected = catalog.entry(table.to_owned()).or_default();
        match kind {
            "field" => {
                expected.fields.insert(name.to_owned());
            }
            "index" => {
                expected.indexes.insert(name.to_owned());
            }
            "event" => {
                expected.events.insert(name.to_owned());
            }
            _ => unreachable!(),
        }
    }
    catalog
}

async fn atelier_table_definitions(
    database: &SurrealAdminContext<'_>,
) -> Result<BTreeMap<String, AtelierTableDefinition>, SurrealStorageError> {
    let mut response = database.query("INFO FOR DB STRUCTURE;").await?;
    let info: SurrealValueData = response.take(0)?;
    match parse_table_definitions(&info) {
        Ok(definitions) => Ok(definitions),
        Err(reason) => fail_closed(database, reason).await,
    }
}

async fn atelier_pin_for_existing_schema(
    database: &SurrealAdminContext<'_>,
) -> Result<&'static str, SurrealStorageError> {
    let Some(state) = read_context_and_state(database).await? else {
        return fail_closed(database, "HANDSHAKE_ATELIER_SCHEMA_STATE_MISSING".into()).await;
    };
    if state.is_exact_current(&database.config) {
        return Ok(EXPECTED_ATELIER_CATALOG_SHA256);
    }
    if !has_production_identity(&state, &database.config)
        || state.generated_surql_sha256 != production_generated_sha256()
        || state.apply_state != "complete"
    {
        return fail_closed(database, "HANDSHAKE_ATELIER_SCHEMA_STATE_MISMATCH".into()).await;
    }
    let observed = inspect_production_schema(database).await?;
    if state.info_fingerprint_sha256 != observed.info_fingerprint_sha256 {
        return fail_closed(database, "HANDSHAKE_ATELIER_SCHEMA_INFO_MISMATCH".into()).await;
    }
    verify_production_module_receipts(database).await?;
    Ok(PRODUCTION_ATELIER_CATALOG_SHA256)
}

async fn verify_atelier_catalog(
    database: &SurrealAdminContext<'_>,
    expected: &BTreeMap<String, ExpectedAtelierTable>,
    pin: &'static str,
) -> Result<(), SurrealStorageError> {
    let expected_tables = expected.keys().cloned().collect::<BTreeSet<_>>();
    let expected_sequences = ATELIER_REQUIRED_SEQUENCES
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<BTreeSet<_>>();
    verify_atelier_catalog_fingerprint(
        database,
        &expected_tables,
        &expected_sequences,
        pin,
    )
    .await
}

#[derive(Serialize)]
struct AtelierCatalogInfoEnvelope {
    table_definitions: BTreeMap<String, SurrealValueData>,
    sequence_definitions: BTreeMap<String, SurrealValueData>,
    table_members: BTreeMap<String, SurrealValueData>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    access_definitions: BTreeMap<String, SurrealValueData>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    function_definitions: BTreeMap<String, SurrealValueData>,
}

async fn verify_atelier_catalog_fingerprint(
    database: &SurrealAdminContext<'_>,
    expected_tables: &BTreeSet<String>,
    expected_sequences: &BTreeSet<String>,
    expected_fingerprint: &str,
) -> Result<(), SurrealStorageError> {
    if expected_fingerprint.bytes().all(|byte| byte == b'0') {
        return fail_closed(
            database,
            "HANDSHAKE_ATELIER_SCHEMA_CATALOG_FINGERPRINT_UNPINNED".to_owned(),
        )
        .await;
    }
    let observed =
        inspect_atelier_catalog_fingerprint(database, expected_tables, expected_sequences).await?;
    if observed != expected_fingerprint {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_ATELIER_SCHEMA_CATALOG_FINGERPRINT_MISMATCH: expected={expected_fingerprint}; observed={observed}"
            ),
        )
        .await;
    }
    Ok(())
}

async fn inspect_atelier_catalog_fingerprint(
    database: &SurrealAdminContext<'_>,
    expected_tables: &BTreeSet<String>,
    expected_sequences: &BTreeSet<String>,
) -> Result<String, SurrealStorageError> {
    inspect_catalog_fingerprint(
        database,
        expected_tables,
        expected_sequences,
        CatalogInspectionScope::Atelier,
    )
    .await
}

#[derive(Clone, Copy)]
enum CatalogInspectionScope {
    Atelier,
    ExactDatabase,
}

async fn inspect_catalog_fingerprint(
    database: &SurrealAdminContext<'_>,
    expected_tables: &BTreeSet<String>,
    expected_sequences: &BTreeSet<String>,
    scope: CatalogInspectionScope,
) -> Result<String, SurrealStorageError> {
    let mut response = database.query("INFO FOR DB STRUCTURE;").await?;
    let database_info: SurrealValueData = response.take(0)?;
    let table_definitions = match parse_named_structures(&database_info, "tables") {
        Ok(definitions) => definitions,
        Err(reason) => return fail_closed(database, reason).await,
    };
    let sequence_definitions = match parse_named_structures(&database_info, "sequences") {
        Ok(definitions) => definitions,
        Err(reason) => return fail_closed(database, reason).await,
    };

    let authority_dependencies = expected_tables.contains("local_accounts");
    let relevant_tables = table_definitions
        .keys()
        .filter(|name| match scope {
            CatalogInspectionScope::Atelier => {
                name.starts_with("atelier_")
                    || *name == "kernel_event_ledger"
                    || (authority_dependencies && expected_tables.contains(*name))
            }
            CatalogInspectionScope::ExactDatabase => true,
        })
        .cloned()
        .collect::<BTreeSet<_>>();
    if &relevant_tables != expected_tables {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_ATELIER_SCHEMA_TABLE_SET_MISMATCH: expected={expected_tables:?} actual={relevant_tables:?}"
            ),
        )
        .await;
    }

    let relevant_sequences = sequence_definitions
        .keys()
        .filter(|name| match scope {
            CatalogInspectionScope::Atelier => {
                name.starts_with("atelier_") || *name == "kernel_event_sequence"
            }
            CatalogInspectionScope::ExactDatabase => true,
        })
        .cloned()
        .collect::<BTreeSet<_>>();
    if &relevant_sequences != expected_sequences {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_ATELIER_SCHEMA_SEQUENCE_SET_MISMATCH: expected={expected_sequences:?} actual={relevant_sequences:?}"
            ),
        )
        .await;
    }

    let table_members = stream::iter(expected_tables.iter().cloned().map(|table| async move {
        let mut response = database
            .query(format!("INFO FOR TABLE `{table}` STRUCTURE;"))
            .await?;
        let info: SurrealValueData = response.take(0)?;
        Ok::<_, SurrealStorageError>((table, canonicalize_info(info)))
    }))
    .buffer_unordered(ATELIER_CATALOG_INFO_CONCURRENCY)
    .try_collect::<Vec<_>>()
    .await?
    .into_iter()
    .collect::<BTreeMap<_, _>>();

    let mut access_definitions = BTreeMap::new();
    let mut function_definitions = BTreeMap::new();
    if authority_dependencies {
        for (category, expected_names, selected) in [
            (
                "accesses",
                authority_catalog_names("access"),
                &mut access_definitions,
            ),
            (
                "functions",
                {
                    // The exact bounded Loom catalog also carries the table-called functions
                    // (LOOM_RECEIPT_TEST_TABLE_FUNCTIONS) its DDL defines beside the authority core.
                    let mut names = authority_catalog_names("function");
                    if matches!(scope, CatalogInspectionScope::ExactDatabase) {
                        names.extend(
                            LOOM_RECEIPT_TEST_TABLE_FUNCTIONS
                                .iter()
                                .map(|name| (*name).to_owned()),
                        );
                    }
                    names
                },
                &mut function_definitions,
            ),
        ] {
            let actual = match parse_named_structures(&database_info, category) {
                Ok(definitions) => definitions,
                Err(reason) => return fail_closed(database, reason).await,
            };
            if matches!(scope, CatalogInspectionScope::ExactDatabase)
                && actual.keys().cloned().collect::<BTreeSet<_>>() != expected_names
            {
                return fail_closed(
                    database,
                    format!("HANDSHAKE_LOOM_SCHEMA_AUTHORITY_SET_MISMATCH: {category}"),
                )
                .await;
            }
            for name in expected_names {
                let Some(definition) = actual.get(&name) else {
                    return fail_closed(database, format!("HANDSHAKE_ATELIER_SCHEMA_AUTHORITY_DEPENDENCY_MISSING: {category}/{name}")).await;
                };
                selected.insert(name, canonicalize_info(definition.clone()));
            }
        }
    }
    let envelope = AtelierCatalogInfoEnvelope {
        access_definitions,
        function_definitions,
        table_definitions: expected_tables
            .iter()
            .filter_map(|name| {
                table_definitions
                    .get(name)
                    .cloned()
                    .map(strip_table_catalog_id)
                    .map(|definition| (name.clone(), canonicalize_info(definition)))
            })
            .collect(),
        sequence_definitions: expected_sequences
            .iter()
            .filter_map(|name| {
                sequence_definitions
                    .get(name)
                    .cloned()
                    .map(|definition| (name.clone(), canonicalize_info(definition)))
            })
            .collect(),
        table_members: table_members
            .into_iter()
            .map(|(name, info)| (name, strip_nested_table_catalog_ids(info)))
            .collect(),
    };
    let canonical_json = serde_json::to_string(&envelope)
        .expect("canonical Atelier structured INFO serializes losslessly");
    Ok(sha256_hex(canonical_json.as_bytes()))
}

fn atelier_schema_ddl() -> String {
    let mut ddl = Vec::new();
    let mut authority_members = Vec::new();
    let mut include_continuation = false;
    let mut include_authority_member_continuation = false;
    let mut statement_depth = 0_i64;
    let mut authority_member_depth = 0_i64;

    let authority = resource_authority_core_block();
    let authority_tables = authority
        .lines()
        .map(str::trim_start)
        .filter_map(|line| line.strip_prefix("DEFINE TABLE OVERWRITE "))
        .filter_map(|rest| rest.split_ascii_whitespace().next())
        .collect::<BTreeSet<_>>();
    let bounded_source = SCHEMA.replacen(authority, "", 1);
    for line in bounded_source.lines() {
        let trimmed = line.trim_start();
        let starts_atelier_statement = trimmed.starts_with("DEFINE TABLE OVERWRITE atelier_")
            || trimmed.starts_with("DEFINE SEQUENCE IF NOT EXISTS atelier_")
            || (trimmed.starts_with("DEFINE FIELD OVERWRITE ")
                && trimmed.contains(" ON TABLE atelier_"))
            || (trimmed.starts_with("DEFINE INDEX OVERWRITE ")
                && trimmed.contains(" ON TABLE atelier_"))
            || (trimmed.starts_with("DEFINE EVENT OVERWRITE ")
                && trimmed.contains(" ON TABLE atelier_"));
        let starts_event_ledger_dependency = trimmed
            .starts_with("DEFINE SEQUENCE IF NOT EXISTS kernel_event_sequence ")
            || trimmed.starts_with("DEFINE TABLE OVERWRITE kernel_event_ledger ")
            || ((trimmed.starts_with("DEFINE FIELD OVERWRITE ")
                || trimmed.starts_with("DEFINE INDEX OVERWRITE "))
                && trimmed.contains(" ON TABLE kernel_event_ledger"));
        let starts_authority_member = (trimmed.starts_with("DEFINE FIELD OVERWRITE ")
            || trimmed.starts_with("DEFINE INDEX OVERWRITE ")
            || trimmed.starts_with("DEFINE EVENT OVERWRITE "))
            && trimmed
                .split_once(" ON TABLE ")
                .and_then(|(_, table_tail)| table_tail.split_ascii_whitespace().next())
                .is_some_and(|table| authority_tables.contains(table.trim_matches('`')));

        // A statement may carry a block whose inner statements end in `;` (an event body or a
        // permission IF block); it ends where its brace depth returns to zero.
        let brace_delta = line.matches('{').count() as i64 - line.matches('}').count() as i64;
        if include_authority_member_continuation || starts_authority_member {
            authority_members.push(line);
            authority_member_depth = (if include_authority_member_continuation { authority_member_depth } else { 0 }) + brace_delta;
            include_authority_member_continuation = !(authority_member_depth <= 0 && trimmed.ends_with(';'));
        } else if include_continuation || starts_atelier_statement || starts_event_ledger_dependency
        {
            ddl.push(line);
            statement_depth = (if include_continuation { statement_depth } else { 0 }) + brace_delta;
            include_continuation = !(statement_depth <= 0 && trimmed.ends_with(';'));
        }
    }

    let mut ddl = ddl.join("\n");
    ddl.push('\n');
    ddl.push_str(authority);
    ddl.push('\n');
    ddl.push_str(&authority_members.join("\n"));
    ddl.push('\n');
    ddl
}

/// Non-authority-core functions that the fields and events of the Loom receipt-test tables call,
/// directly or through another function; part of that bounded catalog.
const LOOM_RECEIPT_TEST_TABLE_FUNCTIONS: [&str; 23] = [
    "mt153_loom_identity_unchanged",
    "mt120_document_delete",
    "mt120_workspace_create",
    "mt172_diagnostics_access",
    "mt172_diagnostics_approved",
    "mt172_diagnostics_bound",
    "mt172_diagnostics_current",
    "mt172_diagnostics_decision",
    "mt172_diagnostics_evidence",
    "mt172_diagnostics_exact_grant",
    "mt172_diagnostics_original",
    "mt172_diagnostics_receipt",
    "mt172_diagnostics_settled",
    "mt172_diagnostics_setup",
    "wp012_first_owner_workspace_actor",
    "wp012_member_recipient_actor",
    "wp012_member_recipient_auth_row",
    "wp012_member_recipient_bound_permit",
    "wp012_member_recipient_issuer_current",
    "wp012_member_recipient_source_current",
    "wp012_member_recipient_without",
    "wp012_member_redemption_identity_update",
    "wp012_navigation_receipt_semantics",
];

const TABLE_NAMES: [&str; TABLE_DEFINITION_COUNT] = [
    "first_owner_administration_origins",
    "first_owner_diagnostics",
    "member_enrollments",
    "member_enrollment_redemption_permits",
    "member_enrollment_recipient_auth_config",
    "access_spaces",
    "adapter_checkpoint",
    "ai_bronze_records",
    "ai_embedding_models",
    "ai_embedding_registry",
    "ai_job_mcp_fields",
    "ai_jobs",
    "ai_silver_records",
    "artifact_publication",
    "assets",
    "atelier_action_receipt",
    "atelier_ai_tag_suggestion",
    "atelier_anchor_verification_record",
    "atelier_backup_manifest",
    "atelier_backup_restore_preflight",
    "atelier_bracket_link_projection",
    "atelier_bulk_operation_receipt",
    "atelier_caption_artifact",
    "atelier_character",
    "atelier_character_document",
    "atelier_character_document_version",
    "atelier_character_relationship",
    "atelier_character_relationship_graph_projection",
    "atelier_character_script",
    "atelier_character_tag",
    "atelier_ckc_search_projection",
    "atelier_collection",
    "atelier_collection_item",
    "atelier_collection_item_unlink_receipt",
    "atelier_collection_metadata_application",
    "atelier_comfy_bridge_probe",
    "atelier_comfy_capability_registration",
    "atelier_comfy_capability_reject",
    "atelier_comfy_declared_output",
    "atelier_comfy_diagnostic_bundle",
    "atelier_comfy_fallback_marker",
    "atelier_comfy_intake_output",
    "atelier_comfy_job",
    "atelier_comfy_output_registration_failure",
    "atelier_comfy_version_metadata",
    "atelier_comfy_workflow_receipt",
    "atelier_comfy_workflow_spec",
    "atelier_command_corpus_blocked",
    "atelier_command_corpus_entry",
    "atelier_command_corpus_parity_report",
    "atelier_command_log",
    "atelier_contact_sheet",
    "atelier_contact_sheet_raster_export_plan",
    "atelier_contact_sheet_svg_artifact",
    "atelier_dcc_panel_projection",
    "atelier_dcc_workflow_panel_projection",
    "atelier_diagnostics_error_taxonomy",
    "atelier_diagnostics_prompt_response_matrix",
    "atelier_diagnostics_session",
    "atelier_diagnostics_validation_matrix",
    "atelier_event",
    "atelier_export_intake_link",
    "atelier_export_manifest_entry",
    "atelier_export_request",
    "atelier_export_result",
    "atelier_filesystem_health_check",
    "atelier_filesystem_health_finding",
    "atelier_fr_workflow_event",
    "atelier_handler_version_matrix",
    "atelier_identity_crop_artifact",
    "atelier_identity_profile",
    "atelier_image_import_request",
    "atelier_intake_batch",
    "atelier_intake_item",
    "atelier_intake_item_loom_projection",
    "atelier_intake_item_metadata",
    "atelier_intake_item_rejection_audit",
    "atelier_intake_request_guard",
    "atelier_md_allowlist_policy",
    "atelier_md_auth_context",
    "atelier_md_checkpoint",
    "atelier_md_download_session",
    "atelier_md_item_state",
    "atelier_md_output_root",
    "atelier_md_session_receipt",
    "atelier_media_annotation",
    "atelier_media_asset",
    "atelier_media_asset_tag",
    "atelier_media_derivative",
    "atelier_media_probe_report",
    "atelier_media_review_metadata",
    "atelier_media_sidecar",
    "atelier_media_source_provenance_ref",
    "atelier_model_apply",
    "atelier_model_config",
    "atelier_model_coordination_lease",
    "atelier_model_manual_drift_guard",
    "atelier_model_manual_row_merge",
    "atelier_model_manual_section",
    "atelier_moodboard",
    "atelier_moodboard_export_request",
    "atelier_moodboard_operation_receipt",
    "atelier_orphan_manifest",
    "atelier_orphan_manifest_item",
    "atelier_pose_calibration",
    "atelier_pose_context_state",
    "atelier_pose_deferred_feature",
    "atelier_pose_head_pose",
    "atelier_pose_rig",
    "atelier_pose_sidecar",
    "atelier_pose_workspace_rig_state",
    "atelier_preference",
    "atelier_prompt_feedback_case",
    "atelier_prompt_feedback_export",
    "atelier_prompt_feedback_rewrite",
    "atelier_prompt_feedback_rule_pack",
    "atelier_prompt_feedback_verdict",
    "atelier_reset_operation",
    "atelier_retrieval_policy",
    "atelier_saved_search",
    "atelier_saved_search_retrieval_projection",
    "atelier_screenshot_artifact_storage",
    "atelier_self_improve_sandbox_run",
    "atelier_sheet_artifact_link",
    "atelier_sheet_field_value_projection",
    "atelier_sheet_parse_snapshot",
    "atelier_sheet_version",
    "atelier_similarity_projection",
    "atelier_similarity_rebuild_job",
    "atelier_source_evidence_record",
    "atelier_sourcing_binding_decision",
    "atelier_sourcing_ingestion_receipt",
    "atelier_sourcing_spec",
    "atelier_spec_drift_finding",
    "atelier_state_probe_catalog_entry",
    "atelier_stealth_capture",
    "atelier_stealth_ref",
    "atelier_stealth_window",
    "atelier_story_beat",
    "atelier_story_card",
    "atelier_synthetic_input_guard",
    "atelier_tag",
    "atelier_tag_note",
    "atelier_tag_rule",
    "atelier_transcript_artifact",
    "atelier_transcript_receipt",
    "atelier_trash_marker",
    "atelier_validator_first_pass_run",
    "atelier_version_mismatch_receipt",
    "atelier_visual_steer_feedback",
    "atelier_web_portfolio_export_request",
    "atelier_web_portfolio_export_result",
    "atelier_work_state_projection",
    "authenticated_sessions",
    "authorization_audit_events",
    "blocks",
    "calendar_activity_spans",
    "calendar_events",
    "calendar_mutation_outbox",
    "calendar_sources",
    "canvas_edges",
    "canvas_nodes",
    "canvases",
    "dependencies",
    "distill_example",
    "distill_job",
    "documents",
    "eval_run",
    "fems_memory_commit_fr_outbox",
    "fems_memory_commit_reports",
    "fems_memory_items",
    "fems_memory_lifecycle_fr_outbox",
    "fems_memory_packs",
    "fems_memory_proposal_request_id_rekey",
    "fems_memory_proposals",
    "fems_workspace_write_anchors",
    "flight_recorder_access_config",
    "flight_recorder_diagnostics",
    "flight_recorder_events",
    "flight_recorder_fr_events",
    "flight_recorder_terminal_output",
    "flight_recorder_tool_payloads",
    "governance_check_runs",
    "handshake_schema_state",
    "kb003_promotion_decisions",
    "kb003_promotion_receipts",
    "kb003_sandbox_policies",
    "kb003_sandbox_runs",
    "kb003_validation_runs",
    "kernel_activity_span",
    "kernel_crdt_snapshots",
    "kernel_crdt_updates",
    "kernel_diagnostic_bundle_manifest",
    "kernel_distillation_candidate",
    "kernel_event_ledger",
    "kernel_idempotency_ledger",
    "kernel_micro_task_job",
    "kernel_model_session_span",
    "kernel_mt_loop_checkpoint",
    "kernel_mt_outcome",
    "kernel_process_lifecycle",
    "kernel_restart_resume_report",
    "kernel_session_checkpoint",
    "kernel_session_queue",
    "kernel_visual_diff_baseline",
    "kernel_visual_diff_request",
    "kernel_visual_diff_result",
    "knowledge_agent_cloud_assistance_receipts",
    "knowledge_agent_quiet_background_work",
    "knowledge_agent_recovery_receipts",
    "knowledge_agent_role_mailbox_handoffs",
    "knowledge_agent_state_recovery_checkpoints",
    "knowledge_agent_worktree_claims",
    "knowledge_claim_conflicts",
    "knowledge_claim_spans",
    "knowledge_claims",
    "knowledge_code_files",
    "knowledge_code_repair_queue",
    "knowledge_code_scip_imports",
    "knowledge_context_bundle_items",
    "knowledge_context_bundles",
    "knowledge_crdt_agent_lane_leases",
    "knowledge_crdt_ai_edit_proposals",
    "knowledge_crdt_denial_receipts",
    "knowledge_crdt_graph_proposals",
    "knowledge_crdt_promoted_facts",
    "knowledge_crdt_recovery_receipts",
    "knowledge_crdt_swarm_checkpoints",
    "knowledge_debug_breakpoints",
    "knowledge_document_backlinks",
    "knowledge_document_embeds",
    "knowledge_edge_spans",
    "knowledge_edges",
    "knowledge_editor_code_nodes",
    "knowledge_entities",
    "knowledge_entity_spans",
    "knowledge_idempotency_keys",
    "knowledge_index_runs",
    "knowledge_ingestion_kind_registry",
    "knowledge_ingestion_policy_decisions",
    "knowledge_ingestion_receipts",
    "knowledge_ingestion_repair_queue",
    "knowledge_ingestion_root_policies",
    "knowledge_ingestion_spans",
    "knowledge_memory_bridge_decisions",
    "knowledge_memory_conflict_detection_findings",
    "knowledge_memory_conflict_detection_jobs",
    "knowledge_memory_conflict_resolution_jobs",
    "knowledge_memory_facts",
    "knowledge_memory_ontology_aliases",
    "knowledge_memory_ontology_terms",
    "knowledge_memory_passages",
    "knowledge_parallel_indexing_lease_queue",
    "knowledge_passage_evidence",
    "knowledge_quick_switcher_recents",
    "knowledge_retrieval_traces",
    "knowledge_rich_document_drafts",
    "knowledge_rich_document_loom_projection_0343_state",
    "knowledge_rich_document_title_anchors",
    "knowledge_rich_document_versions",
    "knowledge_rich_documents",
    "knowledge_schema_registry",
    "knowledge_semantic_catalog_entries",
    "knowledge_source_roots",
    "knowledge_sources",
    "knowledge_spans",
    "knowledge_wiki_projections",
    "knowledge_workbench_layout_states",
    "knowledge_workspace_search_bookmark_states",
    "knowledge_workspace_settings_states",
    "local_account_setup",
    "local_accounts",
    "loom_ai_suggestions",
    "loom_block_knowledge_bridge",
    "loom_block_search_index",
    "loom_block_view_fr_outbox",
    "loom_blocks",
    "loom_canvas_boards",
    "loom_canvas_placements",
    "loom_canvas_visual_edges",
    "loom_collection_members",
    "loom_collections",
    "loom_edges",
    "loom_folder_members",
    "loom_folders",
    "loom_wiki_overlays",
    "media_asset_tiers",
    "micro_tasks",
    "model_session_checkpoints",
    "model_session_messages",
    "model_sessions",
    "mt_iterations",
    "preference_change_receipts",
    "preference_records",
    "principals",
    "protected_resources",
    "replay_candidates",
    "resource_grants",
    "role_mailbox_claim_lease",
    "role_mailbox_handoff_bundle",
    "role_mailbox_message",
    "role_mailbox_thread",
    "session_exchange_credentials",
    "skill_log_entry",
    "skill_log_file_ref",
    "spec_session_log_entries",
    "stage_capture_artifacts",
    "storage_graph_anchors",
    "user_manual_anchors",
    "user_manual_feature_entries",
    "user_manual_legacy_aliases",
    "user_manual_pages",
    "user_manual_sections",
    "user_manual_tool_entries",
    "user_manual_versions",
    "work_packets",
    "workflow_node_executions",
    "workflow_runs",
    "workspace_activation_outcome",
    "workspace_diagnostics_approvals",
    "workspace_diagnostics_requests",
    "workspaces",
    "worktree_vm_bindings",
];

/// Tables whose source `id` column is represented only by the Surreal record ID.
const RECORD_ID_ONLY_TABLES: [&str; 18] = [
    "workspaces",
    "documents",
    "blocks",
    "canvases",
    "canvas_nodes",
    "canvas_edges",
    "ai_jobs",
    "workflow_runs",
    "workflow_node_executions",
    "ai_embedding_registry",
    "calendar_sources",
    "calendar_events",
    "skill_log_entry",
    "skill_log_file_ref",
    "distill_job",
    "adapter_checkpoint",
    "eval_run",
    "preference_change_receipts",
];

/// Referenced targets that retain a domain-facing single-column key alias.
/// Each corresponding field ASSERTs equality with `record::id($this.id)`.
const REFERENCED_BUSINESS_KEY_ALIASES: [(&str, &str); 9] = [
    ("ai_bronze_records", "bronze_id"),
    ("assets", "asset_id"),
    ("loom_blocks", "block_id"),
    ("work_packets", "wp_id"),
    ("kernel_event_ledger", "event_id"),
    ("role_mailbox_thread", "thread_id"),
    ("role_mailbox_claim_lease", "lease_id"),
    ("kernel_micro_task_job", "job_id"),
    ("kernel_model_session_span", "span_id"),
];

#[derive(Debug, Clone, Deserialize, SurrealValue, PartialEq, Eq)]
struct SchemaState {
    version: String,
    revision: i64,
    namespace: String,
    database: String,
    source_manifest_sha256: String,
    generated_surql_sha256: String,
    info_fingerprint_sha256: String,
    apply_state: String,
    target_revision: i64,
}

#[derive(SurrealValue)]
struct BootstrapBindings {
    schema_version: String,
    schema_revision: i64,
    namespace: String,
    database: String,
    source_manifest_sha256: String,
    generated_surql_sha256: String,
}

#[derive(SurrealValue)]
struct FinalizeBindings {
    schema_version: String,
    schema_revision: i64,
    namespace: String,
    database: String,
    source_manifest_sha256: String,
    generated_surql_sha256: String,
    pending_info_fingerprint_sha256: String,
    info_fingerprint_sha256: String,
}

#[derive(SurrealValue)]
struct PredecessorUpgradeBindings {
    schema_version: String,
    predecessor_revision: i64,
    schema_revision: i64,
    namespace: String,
    database: String,
    source_manifest_sha256: String,
    predecessor_generated_surql_sha256: String,
    predecessor_info_fingerprint_sha256: String,
    generated_surql_sha256: String,
    pending_info_fingerprint_sha256: String,
    schema_source: String,
}

impl SchemaState {
    fn is_exact_pre_member_password_policy(
        &self,
        production: bool,
        config: &SurrealStorageConfig,
    ) -> bool {
        let (source, generated, info) = if production {
            (
                PRE_MEMBER_PASSWORD_POLICY_PRODUCTION_SOURCE,
                PRE_MEMBER_PASSWORD_POLICY_PRODUCTION_GENERATED,
                PRE_MEMBER_PASSWORD_POLICY_PRODUCTION_INFO.0,
            )
        } else {
            (
                SCHEMA_LINEAGE_SHA256,
                PRE_MEMBER_PASSWORD_POLICY_BASE_GENERATED,
                PRE_MEMBER_PASSWORD_POLICY_BASE_INFO,
            )
        };
        self.version == SCHEMA_VERSION
            && self.revision == PRE_MEMBER_PASSWORD_POLICY_REVISION
            && self.target_revision == PRE_MEMBER_PASSWORD_POLICY_REVISION
            && self.namespace == config.namespace()
            && self.database == config.database()
            && self.apply_state == "complete"
            && self.source_manifest_sha256 == source
            && self.generated_surql_sha256 == generated
            && self.info_fingerprint_sha256 == info
    }

    fn is_exact_pre_routing(&self, production: bool, config: &SurrealStorageConfig) -> bool {
        revision166::recognizes(self, production, config)
    }

    fn is_exact_pre_member_enrollment(&self, production: bool, config: &SurrealStorageConfig) -> bool {
        self.version == SCHEMA_VERSION
            && self.revision == PRE_MEMBER_ENROLLMENT_REVISION
            && self.target_revision == PRE_MEMBER_ENROLLMENT_REVISION
            && self.namespace == config.namespace() && self.database == config.database()
            && self.apply_state == "complete"
            && self.source_manifest_sha256 == if production {
                PRE_MEMBER_PRODUCTION_SOURCE_SHA256
            } else { SCHEMA_LINEAGE_SHA256 }
            && self.generated_surql_sha256 == if production {
                PRE_MEMBER_PRODUCTION_GENERATED_SHA256
            } else { PRE_MEMBER_BASE_GENERATED_SHA256 }
            && self.info_fingerprint_sha256 == if production {
                PRE_MEMBER_PRODUCTION_INFO_SHA256
            } else { PRE_MEMBER_BASE_INFO_SHA256 }
    }

    fn is_exact_pre_argus_receipt(&self, production: bool, config: &SurrealStorageConfig) -> bool {
        self.version == SCHEMA_VERSION
            && self.revision == PRE_ARGUS_RECEIPT_REVISION
            && self.target_revision == PRE_ARGUS_RECEIPT_REVISION
            && self.namespace == config.namespace() && self.database == config.database()
            && self.apply_state == "complete"
            && self.source_manifest_sha256 == if production {
                PRE_ARGUS_PRODUCTION_SOURCE_SHA256
            } else { SCHEMA_LINEAGE_SHA256 }
            && self.generated_surql_sha256 == if production {
                PRE_ARGUS_PRODUCTION_GENERATED_SHA256
            } else { PRE_ARGUS_RECEIPT_GENERATED_SHA256 }
            && self.info_fingerprint_sha256 == if production {
                PRE_ARGUS_PRODUCTION_INFO_SHA256
            } else { PRE_ARGUS_RECEIPT_INFO_SHA256 }
    }

    fn has_stable_v1_identity(&self, config: &SurrealStorageConfig) -> bool {
        self.version == SCHEMA_VERSION
            && self.revision == SCHEMA_REVISION
            && self.target_revision == SCHEMA_REVISION
            && self.namespace == config.namespace()
            && self.database == config.database()
            && self.source_manifest_sha256 == SCHEMA_LINEAGE_SHA256
    }

    fn is_schema_applied_current(&self, config: &SurrealStorageConfig) -> bool {
        self.has_stable_v1_identity(config)
            && self.generated_surql_sha256 == GENERATED_SURREALQL_SHA256
            && self.apply_state == "schema_applied"
            && self.info_fingerprint_sha256 == PENDING_SCHEMA_INFO_SHA256
    }

    fn is_exact_current(&self, config: &SurrealStorageConfig) -> bool {
        self.has_stable_v1_identity(config)
            && self.generated_surql_sha256 == GENERATED_SURREALQL_SHA256
            && self.apply_state == "complete"
            && ROUTING_SUCCESSOR_BASE_INFO.is_some_and(|expected| self.info_fingerprint_sha256 == expected)
    }

    fn is_exact_pre_mt168_lookup_revision(&self, config: &SurrealStorageConfig) -> bool {
        self.version == SCHEMA_VERSION
            && self.revision == PRE_MT168_LOOKUP_REVISION
            && self.target_revision == PRE_MT168_LOOKUP_REVISION
            && self.namespace == config.namespace()
            && self.database == config.database()
            && self.source_manifest_sha256 == SCHEMA_LINEAGE_SHA256
            && self.generated_surql_sha256 == PRE_MT168_LOOKUP_GENERATED_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_MT168_LOOKUP_INFO_SHA256
    }

    fn has_pre_mt170_identity_revision(&self, config: &SurrealStorageConfig) -> bool {
        self.version == SCHEMA_VERSION
            && self.revision == PRE_MT170_IDENTITY_REVISION
            && self.target_revision == PRE_MT170_IDENTITY_REVISION
            && self.namespace == config.namespace()
            && self.database == config.database()
            && self.source_manifest_sha256 == SCHEMA_LINEAGE_SHA256
    }

    fn is_exact_pre_mt170_identity_revision(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_mt170_identity_revision(config)
            && self.generated_surql_sha256 == PRE_MT170_IDENTITY_GENERATED_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_MT170_IDENTITY_INFO_SHA256
    }

    fn has_pre_indexed_grant_identity(&self, config: &SurrealStorageConfig) -> bool {
        self.version == SCHEMA_VERSION
            && self.revision == PRE_INDEXED_GRANT_REVISION
            && self.target_revision == PRE_INDEXED_GRANT_REVISION
            && self.namespace == config.namespace()
            && self.database == config.database()
            && self.source_manifest_sha256 == SCHEMA_LINEAGE_SHA256
    }

    fn is_exact_pre_indexed_grant_current(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_indexed_grant_identity(config)
            && self.generated_surql_sha256 == PRE_INDEXED_GRANT_GENERATED_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_INDEXED_GRANT_INFO_SHA256
    }

    fn has_pre_document_grant_identity(&self, config: &SurrealStorageConfig) -> bool {
        self.version == SCHEMA_VERSION
            && self.revision == PRE_DOCUMENT_GRANT_REVISION
            && self.target_revision == PRE_DOCUMENT_GRANT_REVISION
            && self.namespace == config.namespace()
            && self.database == config.database()
            && self.source_manifest_sha256 == SCHEMA_LINEAGE_SHA256
    }

    fn is_exact_pre_document_grant_current(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_document_grant_identity(config)
            && self.generated_surql_sha256 == PRE_DOCUMENT_GRANT_GENERATED_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_DOCUMENT_GRANT_INFO_SHA256
    }

    fn has_pre_standalone_loom_update_identity(&self, config: &SurrealStorageConfig) -> bool {
        self.version == SCHEMA_VERSION
            && self.revision == PRE_STANDALONE_LOOM_UPDATE_REVISION
            && self.target_revision == PRE_STANDALONE_LOOM_UPDATE_REVISION
            && self.namespace == config.namespace()
            && self.database == config.database()
            && self.source_manifest_sha256 == SCHEMA_LINEAGE_SHA256
    }

    fn is_exact_pre_standalone_loom_update_current(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_standalone_loom_update_identity(config)
            && self.generated_surql_sha256 == PRE_STANDALONE_LOOM_UPDATE_GENERATED_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_STANDALONE_LOOM_UPDATE_INFO_SHA256
    }

    fn has_pre_canvas_receipt_identity(&self, config: &SurrealStorageConfig) -> bool {
        self.version == SCHEMA_VERSION
            && self.revision == PRE_CANVAS_RECEIPT_REVISION
            && self.target_revision == PRE_CANVAS_RECEIPT_REVISION
            && self.namespace == config.namespace()
            && self.database == config.database()
            && self.source_manifest_sha256 == SCHEMA_LINEAGE_SHA256
    }

    fn is_exact_pre_canvas_receipt_current(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_canvas_receipt_identity(config)
            && self.generated_surql_sha256 == PRE_CANVAS_RECEIPT_GENERATED_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_CANVAS_RECEIPT_INFO_SHA256
    }

    fn has_pre_account_setup_identity(&self, config: &SurrealStorageConfig) -> bool {
        self.version == SCHEMA_VERSION
            && self.revision == PRE_ACCOUNT_SETUP_REVISION
            && self.target_revision == PRE_ACCOUNT_SETUP_REVISION
            && self.namespace == config.namespace()
            && self.database == config.database()
            && self.source_manifest_sha256 == SCHEMA_LINEAGE_SHA256
    }

    fn is_exact_pre_account_setup(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_account_setup_identity(config)
            && self.generated_surql_sha256 == PRE_ACCOUNT_SETUP_GENERATED_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_ACCOUNT_SETUP_INFO_SHA256
    }

    fn is_exact_pre_mt109_current(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_account_setup_identity(config)
            && self.generated_surql_sha256 == PRE_MT109_GENERATED_SURREALQL_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_MT109_SCHEMA_INFO_SHA256
    }

    /// Exact MT-109 current lineage (revision 157 with the authority surface, before the
    /// MT-150 `loom_edges.event_ledger_event_id` receipt binding).
    fn is_exact_pre_mt150_current(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_account_setup_identity(config)
            && self.generated_surql_sha256 == PRE_MT150_GENERATED_SURREALQL_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_MT150_SCHEMA_INFO_SHA256
    }

    /// Exact MT-150 current lineage (revision 157 with the loom_edges receipt binding, before
    /// the MT-141 R9 provenance-ref constraint moved onto `asset_id`).
    fn is_exact_pre_mt141_current(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_account_setup_identity(config)
            && self.generated_surql_sha256 == PRE_MT141_GENERATED_SURREALQL_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_MT141_SCHEMA_INFO_SHA256
    }

    fn is_exact_supported_predecessor(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_account_setup_identity(config)
            && self.generated_surql_sha256 == PREDECESSOR_GENERATED_SURREALQL_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PREDECESSOR_SCHEMA_INFO_SHA256
    }

    /// Exact pre-MT-142 current lineage (revision 157 without the title-anchor table).
    fn is_exact_pre_mt142_current(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_account_setup_identity(config)
            && self.generated_surql_sha256 == PRE_MT142_GENERATED_SURREALQL_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_MT142_SCHEMA_INFO_SHA256
    }

    /// Exact MT-142 current lineage (revision 157 with the title-anchor table, before the
    /// MT-151 journal key and graph anchors).
    fn is_exact_pre_mt151_current(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_account_setup_identity(config)
            && self.generated_surql_sha256 == PRE_MT151_GENERATED_SURREALQL_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_MT151_SCHEMA_INFO_SHA256
    }

    /// Exact MT-151 current lineage (revision 157 with journal_key and graph anchors, before
    /// the MT-152 FEMS workspace write anchors).
    fn is_exact_pre_mt152_current(&self, config: &SurrealStorageConfig) -> bool {
        self.has_pre_account_setup_identity(config)
            && self.generated_surql_sha256 == PRE_MT152_GENERATED_SURREALQL_SHA256
            && self.apply_state == "complete"
            && self.info_fingerprint_sha256 == PRE_MT152_SCHEMA_INFO_SHA256
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaBootstrapOutcome {
    InstalledFresh,
    ReusedExactCurrent,
    ResumedCurrentApply,
    UpgradedSupportedPredecessor,
}

impl SchemaBootstrapOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InstalledFresh => "installed_fresh",
            Self::ReusedExactCurrent => "reused_exact_current",
            Self::ResumedCurrentApply => "resumed_current_apply",
            Self::UpgradedSupportedPredecessor => "upgraded_supported_predecessor",
        }
    }

    const fn reused_existing_schema(self) -> bool {
        !matches!(self, Self::InstalledFresh)
    }
}

/// Receipt derived from the durable state row and live INFO introspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaBootstrapReport {
    pub schema_version: String,
    pub namespace: String,
    pub database: String,
    pub declarative_schema_files: usize,
    pub source_manifest_sha256: String,
    pub generated_surql_sha256: String,
    pub info_fingerprint_sha256: String,
    pub tables_defined: usize,
    pub fields_defined: usize,
    pub indexes_defined: usize,
    pub table_names: Vec<String>,
    pub outcome: SchemaBootstrapOutcome,
    /// Compatibility projection. Prefer [`SchemaBootstrapReport::outcome`] when mutation matters.
    pub reused_existing_schema: bool,
}

#[derive(Debug)]
struct ObservedSchema {
    info_fingerprint_sha256: String,
    tables_defined: usize,
    fields_defined: usize,
    indexes_defined: usize,
    table_names: Vec<String>,
}

#[derive(Serialize)]
struct CanonicalInfoEnvelope {
    database: SurrealValueData,
    tables: BTreeMap<String, SurrealValueData>,
}

#[derive(Debug, Clone, Deserialize, SurrealValue, PartialEq, Eq)]
struct KnowledgeSchemaRegistryMetadata {
    family_key: String,
    table_name: String,
    record_family: String,
    authority_class: String,
    schema_source: String,
    wp_id: String,
    mt_id: String,
}

#[derive(Debug, Clone, Deserialize, SurrealValue, PartialEq, Eq)]
struct PredecessorKnowledgeSchemaRegistryMetadata {
    family_key: String,
    table_name: String,
    record_family: String,
    authority_class: String,
    retired_source: String,
    wp_id: String,
    mt_id: String,
}

fn expected_knowledge_schema_registry_metadata(
) -> Result<Vec<KnowledgeSchemaRegistryMetadata>, String> {
    let mut rows = Vec::new();
    for line in KNOWLEDGE_SCHEMA_REGISTRY_SEED.lines() {
        let line = line.trim();
        if !line.starts_with("{ family_key:") {
            continue;
        }
        let values = line
            .split('\'')
            .skip(1)
            .step_by(2)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if values.len() != 7 {
            return Err(format!(
                "HANDSHAKE_SURREAL_KNOWLEDGE_REGISTRY_SEED_PARSE_FAILED: {line}"
            ));
        }
        rows.push(KnowledgeSchemaRegistryMetadata {
            family_key: values[0].clone(),
            table_name: values[1].clone(),
            record_family: values[2].clone(),
            authority_class: values[3].clone(),
            schema_source: values[4].clone(),
            wp_id: values[5].clone(),
            mt_id: values[6].clone(),
        });
    }
    rows.sort_by(|left, right| left.family_key.cmp(&right.family_key));
    // MT-142 re-pin: 61 historical rows + 0343 state row + rich_document_title_anchors row.
    if rows.len() != 63 {
        return Err(format!(
            "HANDSHAKE_SURREAL_KNOWLEDGE_REGISTRY_SEED_COUNT: expected=63 observed={}",
            rows.len()
        ));
    }
    Ok(rows)
}

fn expected_predecessor_registry_metadata(
) -> Result<Vec<PredecessorKnowledgeSchemaRegistryMetadata>, String> {
    let mut rows = Vec::new();
    let mut family_keys = BTreeSet::new();
    for line in PREDECESSOR_KNOWLEDGE_SCHEMA_REGISTRY_SEED.lines() {
        let line = line.trim();
        if !line.starts_with("['") {
            continue;
        }
        let values = line
            .split('\'')
            .skip(1)
            .step_by(2)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if values.len() != 7 {
            return Err(format!(
                "HANDSHAKE_SURREAL_PREDECESSOR_REGISTRY_SEED_PARSE_FAILED: {line}"
            ));
        }
        if !family_keys.insert(values[0].clone()) {
            return Err(format!(
                "HANDSHAKE_SURREAL_PREDECESSOR_REGISTRY_FAMILY_DUPLICATE: {}",
                values[0]
            ));
        }
        rows.push(PredecessorKnowledgeSchemaRegistryMetadata {
            family_key: values[0].clone(),
            table_name: values[1].clone(),
            record_family: values[2].clone(),
            authority_class: values[3].clone(),
            retired_source: values[4].clone(),
            wp_id: values[5].clone(),
            mt_id: values[6].clone(),
        });
    }
    rows.sort_by(|left, right| left.family_key.cmp(&right.family_key));
    if rows.len() != 61 {
        return Err(format!(
            "HANDSHAKE_SURREAL_PREDECESSOR_REGISTRY_SEED_COUNT: expected=61 observed={}",
            rows.len()
        ));
    }
    Ok(rows)
}

async fn read_knowledge_schema_registry_metadata(
    database: &SurrealAdminContext<'_>,
) -> Result<Vec<KnowledgeSchemaRegistryMetadata>, SurrealStorageError> {
    let mut response = database
        .query(
            "SELECT family_key, table_name, record_family, authority_class, schema_source, \
             wp_id, mt_id FROM knowledge_schema_registry ORDER BY family_key ASC;",
        )
        .await?;
    Ok(response.take(0)?)
}

fn compute_predecessor_registry_hash(
    rows: &[PredecessorKnowledgeSchemaRegistryMetadata],
) -> String {
    let mut sorted = rows.to_vec();
    sorted.sort_by(|left, right| left.family_key.cmp(&right.family_key));
    let mut hasher = Sha256::new();
    hasher.update(PREDECESSOR_KNOWLEDGE_REGISTRY_DOMAIN);
    for row in sorted {
        for field in [
            row.family_key.as_str(),
            row.table_name.as_str(),
            row.record_family.as_str(),
            row.authority_class.as_str(),
            row.retired_source.as_str(),
            row.wp_id.as_str(),
            row.mt_id.as_str(),
        ] {
            hasher.update((field.len() as u32).to_be_bytes());
            hasher.update(field.as_bytes());
        }
    }
    format!("{:x}", hasher.finalize())
}

async fn ensure_supported_predecessor_registry(
    database: &SurrealAdminContext<'_>,
) -> Result<(), SurrealStorageError> {
    let mut response = database
        .query(
            "SELECT family_key, table_name, record_family, authority_class, \
             migration_file AS retired_source, wp_id, mt_id \
             FROM knowledge_schema_registry ORDER BY family_key ASC;",
        )
        .await?;
    let observed: Vec<PredecessorKnowledgeSchemaRegistryMetadata> = response.take(0)?;
    if observed.len() != 61
        || observed.iter().any(|row| row.retired_source.is_empty())
        || compute_predecessor_registry_hash(&observed) != PREDECESSOR_KNOWLEDGE_REGISTRY_SHA256
    {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_PREDECESSOR_KNOWLEDGE_REGISTRY_DIVERGENT: rows={}; sha256={}",
                observed.len(),
                compute_predecessor_registry_hash(&observed)
            ),
        )
        .await;
    }
    Ok(())
}

async fn ensure_knowledge_schema_registry(
    database: &SurrealAdminContext<'_>,
) -> Result<(), SurrealStorageError> {
    let expected = match expected_knowledge_schema_registry_metadata() {
        Ok(expected) => expected,
        Err(reason) => return fail_closed(database, reason).await,
    };
    let observed = read_knowledge_schema_registry_metadata(database).await?;
    if observed == expected {
        return Ok(());
    }
    if !observed.is_empty() {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_KNOWLEDGE_REGISTRY_DIVERGENT: expected={expected:?}; observed={observed:?}"
            ),
        )
        .await;
    }
    database.query(KNOWLEDGE_SCHEMA_REGISTRY_SEED).await?;
    let seeded = read_knowledge_schema_registry_metadata(database).await?;
    if seeded != expected {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_KNOWLEDGE_REGISTRY_SEED_VERIFY_FAILED: expected={expected:?}; observed={seeded:?}"
            ),
        )
        .await;
    }
    Ok(())
}

/// The fresh-bootstrap execution plan of [`SCHEMA`], split into two queries.
struct FreshBootstrapScript {
    /// `BEGIN` ... every table, field, event, function and access definition ... `COMMIT`.
    definitions: String,
    /// Every `DEFINE INDEX` of the first transaction as its own statement (no explicit
    /// transaction), then the statements [`SCHEMA`] already runs after its transaction, then
    /// `BEGIN` ... the `schema_applied` receipt ... `COMMIT`.
    indexes_and_rest: String,
}

/// Splits the compiled [`SCHEMA`] for a fresh bootstrap (IV 2026-09-23, second zero-CPU hang root
/// cause): SurrealDB 3.2.0 runs an index builder per `DEFINE INDEX`
/// (surrealdb-core-3.2.0 `expr/statements/define/index.rs:229-235`), and the builder retries a
/// retryable transaction conflict every 100 ms without a bound (`kvs/index/builder.rs:822-832`)
/// while ~4,500 other definitions share its transaction (IV dump evidence: the builder's
/// `mark_durable_online` commit keeps retrying while an outer transaction holds its snapshot).
/// Every index therefore runs after the definitions transaction committed, each as its own
/// statement outside any explicit transaction (one implicit transaction and one build at a time),
/// on the still-empty tables (blocking, no `CONCURRENTLY`). The `schema_applied` receipt moves
/// into a final short transaction after every index is online and every post-transaction
/// statement ran. The compiled text, its hash and the declarative catalog are unchanged; only
/// execution is split. Statements are moved whole (continuation lines until `;`) and in source
/// order.
fn fresh_bootstrap_script(schema: &str) -> Result<FreshBootstrapScript, String> {
    const RECEIPT_START: &str = "UPSERT handshake_schema_state:primary SET";
    let lines = schema.lines().collect::<Vec<_>>();
    let begin = lines
        .iter()
        .position(|line| *line == "BEGIN TRANSACTION;")
        .ok_or("schema has no BEGIN TRANSACTION")?;
    let commit = lines
        .iter()
        .position(|line| *line == "COMMIT TRANSACTION;")
        .ok_or("schema has no COMMIT TRANSACTION")?;
    if commit <= begin {
        return Err("COMMIT precedes BEGIN".to_owned());
    }
    let mut definitions = lines[..commit]
        .iter()
        .map(|line| (*line).to_owned())
        .collect::<Vec<_>>();
    let mut kept = Vec::with_capacity(definitions.len());
    let mut indexes = Vec::new();
    let mut receipt = Vec::new();
    let mut continuation: Option<bool> = None; // Some(true) = index, Some(false) = receipt
    for (offset, line) in definitions.drain(..).enumerate() {
        let inside = offset > begin;
        let trimmed = line.trim_end();
        let target = match continuation {
            Some(kind) => Some(kind),
            None if inside && line.starts_with("DEFINE INDEX ") => Some(true),
            None if inside && line.starts_with(RECEIPT_START) => Some(false),
            None => None,
        };
        match target {
            Some(true) => indexes.push(line.clone()),
            Some(false) => receipt.push(line.clone()),
            None => kept.push(line.clone()),
        }
        continuation = match target {
            Some(kind) if !trimmed.ends_with(';') => Some(kind),
            _ => None,
        };
    }
    if continuation.is_some() {
        return Err("unterminated moved statement before COMMIT".to_owned());
    }
    if indexes.is_empty() || receipt.is_empty() {
        return Err(format!(
            "expected indexes and the schema_applied receipt inside the transaction (indexes={}, receipt_lines={})",
            indexes.len(),
            receipt.len()
        ));
    }
    let mut definitions = kept.join("\n");
    definitions.push_str("\nCOMMIT TRANSACTION;\n");
    let mut indexes_and_rest = indexes.join("\n");
    indexes_and_rest.push('\n');
    indexes_and_rest.push_str(&lines[commit + 1..].join("\n"));
    indexes_and_rest.push_str("\nBEGIN TRANSACTION;\n");
    indexes_and_rest.push_str(&receipt.join("\n"));
    indexes_and_rest.push_str("\nCOMMIT TRANSACTION;\n");
    Ok(FreshBootstrapScript {
        definitions,
        indexes_and_rest,
    })
}

/// True only for the interrupted fresh bootstrap: the live table set is exactly the compiled
/// [`TABLE_NAMES`] and the bootstrap receipt row does not exist. Any other state (empty, current,
/// predecessor, foreign) is left to [`read_context_and_state`], which fails closed as before.
async fn definitions_committed_without_receipt(
    database: &SurrealAdminContext<'_>,
) -> Result<bool, SurrealStorageError> {
    let mut response = database.query("INFO FOR DB STRUCTURE;").await?;
    let database_info: SurrealValueData = response.take(0)?;
    let Ok(tables) = parse_named_array(&database_info, "tables") else {
        return Ok(false);
    };
    let live = tables.iter().map(String::as_str).collect::<BTreeSet<_>>();
    let compiled = TABLE_NAMES.iter().copied().collect::<BTreeSet<_>>();
    if live != compiled {
        return Ok(false);
    }
    let mut receipt = database
        .query(format!("SELECT VALUE id FROM {BOOTSTRAP_STATE_TABLE};"))
        .await?;
    let rows: Vec<RecordId> = receipt.take(0)?;
    Ok(rows.is_empty())
}

// Only an independently observed whole engine catalog can populate this pin.
// Source/catalog digests below are provenance, never substitutes for INFO.
// Revision 165 awaits independent FINAL INFO measurement and confirmation.
// Revision166 FINAL measured by the owning test; independent confirmation remains required.
const EXPECTED_PRODUCTION_SCHEMA_PIN: Option<(&str, usize, usize)> = Some(("0115112c2aaa1e277d2add3da50a0f4dc7e2aebfe8b878fd81fd481a4f2d8a19", 4557, 935));

fn production_schema_sources() -> Vec<(&'static str, &'static str)> {
    vec![
        ("shared", SCHEMA),
        ("model_registry", include_str!("model_registry_schema.surql")),
        ("loom_search", include_str!("loom_search_schema.surql")),
        ("model_lane_state", super::model_lane::SCHEMA_STATE),
        ("model_lane", include_str!("model_lane_schema.surql")),
        ("cloud_model_lane_state", super::cloud_model_lane::SCHEMA_STATE),
        ("cloud_model_lane", include_str!("cloud_model_lane_schema.surql")),
        ("process_ledger", include_str!("process_ledger_schema.surql")),
        ("palmistry_state", super::palmistry::SCHEMA_STATE),
        ("palmistry", include_str!("palmistry_schema.surql")),
        ("swarm_outbox_state", super::swarm_outbox::SCHEMA_STATE),
        ("swarm_outbox", include_str!("swarm_outbox_schema.surql")),
        ("user_manual_knowledge", include_str!("user_manual_knowledge_schema.surql")),
        ("workspace_settings_state", super::workspace_settings::SCHEMA_STATE),
        ("workspace_settings", include_str!("workspace_settings_schema.surql")),
    ]
}

fn production_generated_sha256() -> String {
    sha256_hex(serde_json::to_string(&production_schema_sources())
        .expect("ordered static schema sources serialize").as_bytes())
}

fn production_source_sha256() -> String {
    let manifest = production_schema_sources().into_iter()
        .map(|(name, source)| (name, sha256_hex(source.as_bytes()))).collect::<Vec<_>>();
    sha256_hex(serde_json::to_string(&(SCHEMA_VERSION, SCHEMA_REVISION, SCHEMA_LINEAGE_SHA256, manifest))
        .expect("compiled schema lineage serializes").as_bytes())
}

// Extend the owning declaration inventory with the same token identities. Later
// OVERWRITE replaces an identity; IF NOT EXISTS preserves it. The whole INFO pin
// still verifies definitions, implicit engine fields and every catalog category.
const ROUTING_SHARED_RECEIPT_DELTA: &str = r####"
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
"####;

// Exact shared declaration delta reversed before the frozen revision166 reconstruction.
// This source provenance does not qualify revision167 engine INFO.
const RECOVERY_SHARED_RECEIPT_DELTA: &str = r####"    IF !$write AND $wp012_recovery_head_only = true {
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
"####;

const RECOVERY_HEAD_SHARED_FIELD_DELTAS: &[(&str, &str)] = &[
    (r####"DEFINE FIELD OVERWRITE payload_hash ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_head_only != true;"####, r####"DEFINE FIELD OVERWRITE payload_hash ON TABLE kernel_event_ledger TYPE string;"####),
    (r####"DEFINE FIELD OVERWRITE payload ON TABLE kernel_event_ledger TYPE object FLEXIBLE PERMISSIONS FOR select WHERE $wp012_recovery_head_only != true;"####, r####"DEFINE FIELD OVERWRITE payload ON TABLE kernel_event_ledger TYPE object FLEXIBLE;"####),
    (r####"DEFINE FIELD OVERWRITE payload.* ON TABLE kernel_event_ledger TYPE any PERMISSIONS FOR select WHERE $wp012_recovery_head_only != true;"####, r####"DEFINE FIELD OVERWRITE payload.* ON TABLE kernel_event_ledger TYPE any;"####),
];

const MODEL_REGISTRY_SHARED_RECEIPT_DELTA: &str = r####"    IF $source = 'model_runtime_registry' AND $aggregate = 'model_runtime_active_selection'
        AND $event IN ['MODEL_RUNTIME_SELECTION_RECORDED', 'MODEL_RUNTIME_SELECTION_REBOUND'] {
        RETURN $aggregate_id = $payload.purpose AND $capability = 'fs.write' AND $action IN ['create', 'update']
            AND fn::wp012_model_registry_request($payload, $write)
            AND fn::wp012_model_registry_active_payload($payload, $event, $write)
            AND ($event != 'MODEL_RUNTIME_SELECTION_REBOUND' OR ($action = 'update' AND $actor_kind = 'operator'))
            AND (!$write OR ($wp012_original_resource = record::id($resource)
                AND $wp012_original_action = $action AND $wp012_original_capability = $capability));
    };
"####;

const MODEL_REGISTRY_SHARED_POLICY_DELTAS: &[(&str, &str)] = &[
    (r####"PERMISSIONS FOR select WHERE (fn::wp012_palmistry_watcher_start($this, false) OR fn::wp012_model_registry_process_read($this)) FOR create"####, r####"PERMISSIONS FOR select WHERE fn::wp012_palmistry_watcher_start($this, false) FOR create"####),
    (r####"OR fn::wp012_palmistry_watcher_read_receipt($this) OR fn::wp012_model_registry_process_receipt_read($this) OR fn::wp012_member_revoke_receipt"####, r####"OR fn::wp012_palmistry_watcher_read_receipt($this) OR fn::wp012_member_revoke_receipt"####),
    (r####"ELSE { fn::mt109_has_workspace_access($wsids[0], 'read', 'fs.read') OR ($wp012_original_action = 'update' AND $wp012_original_capability = 'fs.write' AND fn::wp012_model_registry_request($payload, true)) };
    };
    RETURN $event = 'KNOWLEDGE_RETRIEVAL_TRACE_RECORDED'"####, r####"ELSE { fn::mt109_has_workspace_access($wsids[0], 'read', 'fs.read') };
    };
    RETURN $event = 'KNOWLEDGE_RETRIEVAL_TRACE_RECORDED'"####),
];

const RECOVERY_DISCOVERY_SHARED_DELTAS: &[(&str, &str)] = &[
    (r#####"    PERMISSIONS FOR select WHERE IF $wp012_recovery_discovery_only = true { fn::wp012_recovery_discovery_access($this) } ELSE IF aggregate_type = 'producer_association'"#####, r#####"    PERMISSIONS FOR select WHERE IF aggregate_type = 'producer_association'"#####),
    (r#####"DEFINE FUNCTION OVERWRITE fn::wp012_navigation_receipt_semantics($row: object) {
    IF $wp012_recovery_discovery_only = true { RETURN NONE; };
"#####, r#####"DEFINE FUNCTION OVERWRITE fn::wp012_navigation_receipt_semantics($row: object) {
"#####),
    (r#####"DEFINE FIELD OVERWRITE session_run_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE session_run_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE idempotency_key ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE idempotency_key ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE correlation_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE correlation_id ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE payload_hash ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_recovery_head_only != true);
"#####, r#####"DEFINE FIELD OVERWRITE payload_hash ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_head_only != true;
"#####),
    (r#####"DEFINE FIELD OVERWRITE payload ON TABLE kernel_event_ledger TYPE object FLEXIBLE PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_recovery_head_only != true);
"#####, r#####"DEFINE FIELD OVERWRITE payload ON TABLE kernel_event_ledger TYPE object FLEXIBLE PERMISSIONS FOR select WHERE $wp012_recovery_head_only != true;
"#####),
    (r#####"DEFINE FIELD OVERWRITE payload.* ON TABLE kernel_event_ledger TYPE any PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_recovery_head_only != true);
"#####, r#####"DEFINE FIELD OVERWRITE payload.* ON TABLE kernel_event_ledger TYPE any PERMISSIONS FOR select WHERE $wp012_recovery_head_only != true;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input ON TABLE kernel_event_ledger TYPE option<object>
    VALUE fn::wp012_navigation_receipt_semantics($this)
    ASSERT $value = fn::wp012_navigation_receipt_semantics($this)
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_original_purpose = 'navigation_read'
        AND fn::wp012_model_lane_navigation_receipt_input_access($this));
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input ON TABLE kernel_event_ledger TYPE option<object>
    VALUE fn::wp012_navigation_receipt_semantics($this)
    ASSERT $value = fn::wp012_navigation_receipt_semantics($this)
    PERMISSIONS FOR select WHERE $wp012_original_purpose = 'navigation_read'
        AND fn::wp012_model_lane_navigation_receipt_input_access($this);
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.schema_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.schema_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.proposal_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.proposal_id ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.diff_sha256 ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.diff_sha256 ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.document_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.document_id ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.crdt_document_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.crdt_document_id ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.recorded_event_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.recorded_event_id ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.reviewer_principal_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.reviewer_principal_id ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.reviewer_authenticated_session_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.reviewer_authenticated_session_id ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.reviewer_action ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.reviewer_action ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.reviewer_capability_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.reviewer_capability_id ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.reviewer_resource_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.reviewer_resource_id ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.reviewer_grant_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.reviewer_grant_id ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.review_state ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.review_state ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.applied_update_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.applied_update_id ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.applied_update_sha256 ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.applied_update_sha256 ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.approved_diff_sha256 ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.approved_diff_sha256 ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.base_state_vector ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.base_state_vector ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.decided_by ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.decided_by ON TABLE kernel_event_ledger TYPE option<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.base_update_seq ON TABLE kernel_event_ledger TYPE option<int> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.base_update_seq ON TABLE kernel_event_ledger TYPE option<int>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence ON TABLE kernel_event_ledger TYPE option<object> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence ON TABLE kernel_event_ledger TYPE option<object>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.schema_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.schema_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.operation ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.operation ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.proposal_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.proposal_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.document_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.document_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.crdt_document_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.crdt_document_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.recorded_event_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.recorded_event_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.approval_event_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.approval_event_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.base_update_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.base_update_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.base_snapshot_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.base_snapshot_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.base_snapshot_event_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.base_snapshot_event_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.base_update_event_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.base_update_event_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.update_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.update_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.update_event_id ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.update_event_id ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.approved_diff_sha256 ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.approved_diff_sha256 ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.yjs_update_sha256 ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.yjs_update_sha256 ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.canonical_base_materialization_sha256 ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.canonical_base_materialization_sha256 ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.canonical_post_materialization_sha256 ON TABLE kernel_event_ledger TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.canonical_post_materialization_sha256 ON TABLE kernel_event_ledger TYPE string;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.base_update_seq ON TABLE kernel_event_ledger TYPE int PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.base_update_seq ON TABLE kernel_event_ledger TYPE int;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.update_seq ON TABLE kernel_event_ledger TYPE int PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.update_seq ON TABLE kernel_event_ledger TYPE int;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.approval_event_sequence ON TABLE kernel_event_ledger TYPE int PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.approval_event_sequence ON TABLE kernel_event_ledger TYPE int;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.update_event_sequence ON TABLE kernel_event_ledger TYPE int PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.update_event_sequence ON TABLE kernel_event_ledger TYPE int;
"#####),
    (r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.path ON TABLE kernel_event_ledger TYPE array<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE navigation_semantic_input.application_evidence.path ON TABLE kernel_event_ledger TYPE array<string>;
"#####),
    (r#####"DEFINE FIELD OVERWRITE created_at ON TABLE kernel_event_ledger TYPE datetime DEFAULT time::now() PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE created_at ON TABLE kernel_event_ledger TYPE datetime DEFAULT time::now();
"#####),
    (r#####"DEFINE FIELD OVERWRITE authority_resource_id ON TABLE kernel_event_ledger TYPE option<record<protected_resources>> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE authority_resource_id ON TABLE kernel_event_ledger TYPE option<record<protected_resources>> PERMISSIONS FULL;
"#####),
    (r#####"DEFINE FIELD OVERWRITE authority_grant_id ON TABLE kernel_event_ledger TYPE option<record<resource_grants>> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE authority_grant_id ON TABLE kernel_event_ledger TYPE option<record<resource_grants>> PERMISSIONS FULL;
"#####),
    (r#####"DEFINE FIELD OVERWRITE authority_session_id ON TABLE kernel_event_ledger TYPE option<record<authenticated_sessions>> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE authority_session_id ON TABLE kernel_event_ledger TYPE option<record<authenticated_sessions>> PERMISSIONS FULL;
"#####),
    (r#####"DEFINE FIELD OVERWRITE authority_capability_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE authority_capability_id ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FULL;
"#####),
    (r#####"DEFINE FIELD OVERWRITE authority_action ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE authority_action ON TABLE kernel_event_ledger TYPE option<string> PERMISSIONS FULL;
"#####),
    (r#####"DEFINE FIELD OVERWRITE authority_parent_resource_id ON TABLE kernel_event_ledger TYPE option<record<protected_resources>> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
"#####, r#####"DEFINE FIELD OVERWRITE authority_parent_resource_id ON TABLE kernel_event_ledger TYPE option<record<protected_resources>> PERMISSIONS FULL;
"#####),
    (r#####"engine_kind ON TABLE kernel_process_lifecycle TYPE 'llamacpp' | 'llama_cpp' | 'candle' | 'genie_x' |"#####, r#####"engine_kind ON TABLE kernel_process_lifecycle TYPE 'llamacpp' | 'llama_cpp' | 'candle' |"#####),
];

const MODEL_REGISTRY_REBIND_SHARED_DELTA: &str = r####"    IF $source = 'model_runtime_registry' AND $aggregate = 'model_runtime_registry'
        AND $event = 'MODEL_RUNTIME_SELECTION_REBOUND' {
        RETURN $capability = 'fs.write' AND $action = 'update' AND $actor_kind = 'operator'
            AND fn::wp012_model_registry_rebind_payload($payload)
            AND fn::wp012_model_registry_request($payload, $write)
            AND (!$write OR ($wp012_original_resource = record::id($resource)
                AND $wp012_original_action = 'update' AND $wp012_original_capability = 'fs.write'
                AND $auth.principal_id.actor_kind = 'operator'));
    };
"####;

const MODEL_REGISTRY_REOBSERVE_SHARED_DELTAS: &[(&str, &str)] = &[
    (r#####"ELSE { fn::mt109_has_workspace_access($wsids[0], 'read', 'fs.read') OR ($wp012_original_action IN ['create', 'update'] AND $wp012_original_capability = 'fs.write' AND fn::wp012_model_registry_request($payload, true)) };"#####, r#####"ELSE { fn::mt109_has_workspace_access($wsids[0], 'read', 'fs.read') OR ($wp012_original_action = 'update' AND $wp012_original_capability = 'fs.write' AND fn::wp012_model_registry_request($payload, true)) };"#####),
];

const MEMBER_PASSWORD_POLICY_GUARD: &str = r#"    IF $access NOT IN ['member_enrollment_recipient_inspection', 'member_enrollment_recipient_installer', 'member_enrollment_recipient'] { RETURN false; };
"#;

fn restore_pre_member_password_policy_schema(source: String) -> String {
    let source = revision168::restore_shared_schema(revision169::restore_shared_schema(source));
    const HEADER: &str = "DEFINE FUNCTION OVERWRITE fn::wp012_member_redemption_password_read($target: object) {\n";
    let current = format!("{HEADER}{MEMBER_PASSWORD_POLICY_GUARD}");
    assert!(source.matches(&current).count() <= 1,
        "member password policy guard must not be duplicated in its definition");
    source.replacen(&current, HEADER, 1)
}

fn restore_pre_routing_shared_schema(source: String) -> String {
    let mut source = restore_pre_member_password_policy_schema(source);
    assert!(source.matches(MODEL_REGISTRY_REBIND_SHARED_DELTA).count() <= 1,
        "model registry rebind shared delta must not be duplicated");
    source = source.replacen(MODEL_REGISTRY_REBIND_SHARED_DELTA, "", 1);
    for (current, predecessor) in MODEL_REGISTRY_REOBSERVE_SHARED_DELTAS {
        assert!(source.matches(current).count() <= 1, "model registry reobservation delta must not be duplicated");
        source = source.replacen(current, predecessor, 1);
    }
    for (current, predecessor) in RECOVERY_DISCOVERY_SHARED_DELTAS {
        assert!(source.matches(current).count() <= 1, "recovery discovery shared delta must not be duplicated");
        source = source.replacen(current, predecessor, 1);
    }
    assert!(source.matches(MODEL_REGISTRY_SHARED_RECEIPT_DELTA).count() <= 1,
        "model registry shared receipt delta must not be duplicated");
    source = source.replacen(MODEL_REGISTRY_SHARED_RECEIPT_DELTA, "", 1);
    for (current, predecessor) in MODEL_REGISTRY_SHARED_POLICY_DELTAS {
        assert!(source.matches(current).count() <= 1, "model registry shared policy delta must not be duplicated");
        source = source.replacen(current, predecessor, 1);
    }
    for (current, predecessor) in RECOVERY_HEAD_SHARED_FIELD_DELTAS {
        assert!(source.matches(current).count() <= 1, "recovery head field delta must not be duplicated");
        source = source.replacen(current, predecessor, 1);
    }
    assert!(source.matches(RECOVERY_SHARED_RECEIPT_DELTA).count() <= 1,
        "recovery shared receipt delta must not be duplicated");
    let source = source.replacen(RECOVERY_SHARED_RECEIPT_DELTA, "", 1);
    assert!(source.matches(ROUTING_SHARED_RECEIPT_DELTA).count() <= 1,
        "routing shared receipt delta must not be duplicated");
    source.replacen(ROUTING_SHARED_RECEIPT_DELTA, "\n", 1)
        .replacen("DEFINE FIELD OVERWRITE engine_profile_binding ON TABLE model_sessions TYPE option<object> FLEXIBLE;",
            "DEFINE FIELD OVERWRITE engine_profile_binding ON TABLE model_sessions FLEXIBLE TYPE option<object>;", 1)
}

fn routing_receipt_upgrade_statements() -> String {
    format!("{}\n", schema_function_definition("wp012_model_lane_receipt"))
}
const ROUTING_CATALOG_ADDITIONS: &[&str] = &[
    "event:model_lane_authority:wp012_run_attachment_update",
    "function:fn::wp012_promotion_current",
    "function:fn::wp012_promotion_current_body",
    "function:fn::wp012_promotion_durable_body",
    "function:fn::wp012_promotion_durable_decision",
    "function:fn::wp012_promotion_frame",
    "function:fn::wp012_promotion_identity",
    "function:fn::wp012_promotion_ledger_identity",
    "function:fn::wp012_promotion_lineage",
    "function:fn::wp012_promotion_public_receipt",
    "function:fn::wp012_promotion_public_record",
    "function:fn::wp012_promotion_read_basis",
    "function:fn::wp012_promotion_receipt",
    "function:fn::wp012_promotion_role_selection",
    "function:fn::wp012_promotion_scope",
    "function:fn::wp012_promotion_scope_matches",
    "function:fn::wp012_promotion_selected_read",
    "function:fn::wp012_promotion_source_access",
    "function:fn::wp012_routing_ack_fence",
    "function:fn::wp012_routing_ack_read_receipt",
    "function:fn::wp012_routing_ack_read_source",
    "function:fn::wp012_routing_ack_receipt_read",
    "function:fn::wp012_routing_artifact_message",
    "function:fn::wp012_routing_authority_snapshot",
    "function:fn::wp012_routing_execution_projection",
    "function:fn::wp012_routing_extra_link_access",
    "function:fn::wp012_routing_extra_receipt",
    "function:fn::wp012_routing_model_lane_receipt",
    "function:fn::wp012_routing_original",
    "function:fn::wp012_routing_receipt",
    "function:fn::wp012_routing_record_access",
    "function:fn::wp012_routing_response_message",
    "function:fn::wp012_routing_role_receipt",
    "function:fn::wp012_routing_role_source_access",
    "function:fn::wp012_routing_selected",
    "function:fn::wp012_routing_source_access",
    "function:fn::wp012_routing_source_identity",
    "function:fn::wp012_routing_write_fence",
    "function:fn::wp012_run_attachment_authority",
    "function:fn::wp012_run_attachment_identity",
    "function:fn::wp012_run_attachment_merge",
    "function:fn::wp012_run_attachment_receipt",
];

const REVISION_172_SHARED_CATALOG_ADDITIONS: &[&str] = &[
    "event:workspace_activation_outcome:workspace_activation_outcome_transition_guard",
    "field:ai_jobs:creation_basis_json",
    "field:ai_jobs:creation_basis_sha256",
    "field:workspace_activation_outcome:applied_at",
    "field:workspace_activation_outcome:envelope_json",
    "field:workspace_activation_outcome:prepared_at",
    "field:workspace_activation_outcome:result_json",
    "field:workspace_activation_outcome:state",
    "field:workspace_activation_outcome:witness_json",
    "field:worktree_vm_bindings:access_space_id",
    "field:worktree_vm_bindings:actor_principal_id",
    "field:worktree_vm_bindings:adapter_id",
    "field:worktree_vm_bindings:authenticated_session_id",
    "field:worktree_vm_bindings:binding_id",
    "field:worktree_vm_bindings:binding_state",
    "field:worktree_vm_bindings:event_ledger_event_id",
    "field:worktree_vm_bindings:event_ledger_event_type",
    "field:worktree_vm_bindings:event_ledger_payload_hash",
    "field:worktree_vm_bindings:failure_reason",
    "field:worktree_vm_bindings:generation",
    "field:worktree_vm_bindings:latest_snapshot_json",
    "field:worktree_vm_bindings:owner_account_id",
    "field:worktree_vm_bindings:process_handle_json",
    "field:worktree_vm_bindings:reservation_id",
    "field:worktree_vm_bindings:updated_at_unix_ms",
    "field:worktree_vm_bindings:workspace_id",
    "field:worktree_vm_bindings:worktree_id",
    "function:fn::wp012_kernel_actor_kind",
    "index:worktree_vm_bindings:worktree_vm_binding_id_unique",
    "table:workspace_activation_outcome",
    "table:worktree_vm_bindings",
    // MT-172 batch-05: DX-172-LINKED-LEDGER-READ-01 and DX-172-GRANT-HOLDER-RESOURCE-READ-01.
    "function:fn::wp012_model_lane_linked_ledger_read",
    "function:fn::wp012_resource_grant_holder_read",
    // MT-172 batch-06: DX-172-CRDT-OWN-LEDGER-READ-01.
    "function:fn::wp012_model_lane_crdt_own_ledger_read",
    "field:first_owner_diagnostics:account",
    "field:first_owner_diagnostics:channel_hash",
    "field:first_owner_diagnostics:created_at",
    "field:first_owner_diagnostics:delegated_capabilities",
    "field:first_owner_diagnostics:operator_principal",
    "field:first_owner_diagnostics:policy_version",
    "field:first_owner_diagnostics:request_id",
    "field:first_owner_diagnostics:setup_operation_id",
    "field:first_owner_diagnostics:setup_receipt",
    "field:first_owner_diagnostics:space",
    "field:workspace_diagnostics_approvals:decision",
    "field:workspace_diagnostics_approvals:grant",
    "field:workspace_diagnostics_approvals:request",
    "field:workspace_diagnostics_approvals:workspace_created_at",
    "field:workspace_diagnostics_approvals:workspace_updated_at",
    "field:workspace_diagnostics_requests:account",
    "field:workspace_diagnostics_requests:account_epoch",
    "field:workspace_diagnostics_requests:account_session",
    "field:workspace_diagnostics_requests:channel_hash",
    "field:workspace_diagnostics_requests:created_at",
    "field:workspace_diagnostics_requests:decision",
    "field:workspace_diagnostics_requests:expires_at",
    "field:workspace_diagnostics_requests:grant",
    "field:workspace_diagnostics_requests:name",
    "field:workspace_diagnostics_requests:operation_id",
    "field:workspace_diagnostics_requests:payload_hash",
    "field:workspace_diagnostics_requests:policy_version",
    "field:workspace_diagnostics_requests:principal",
    "field:workspace_diagnostics_requests:principal_epoch",
    "field:workspace_diagnostics_requests:request_id",
    "field:workspace_diagnostics_requests:resource",
    "field:workspace_diagnostics_requests:setup_operation_id",
    "field:workspace_diagnostics_requests:space",
    "field:workspace_diagnostics_requests:space_epoch",
    "field:workspace_diagnostics_requests:workspace",
    "function:fn::mt153_loom_asset_receipt",
    "function:fn::mt172_diagnostics_access",
    "function:fn::mt172_diagnostics_actor",
    "function:fn::mt172_diagnostics_approve",
    "function:fn::mt172_diagnostics_approved",
    "function:fn::mt172_diagnostics_bound",
    "function:fn::mt172_diagnostics_current",
    "function:fn::mt172_diagnostics_decision",
    "function:fn::mt172_diagnostics_evidence",
    "function:fn::mt172_diagnostics_exact_grant",
    "function:fn::mt172_diagnostics_grant_create",
    "function:fn::mt172_diagnostics_issue_event",
    "function:fn::mt172_diagnostics_original",
    "function:fn::mt172_diagnostics_receipt",
    "function:fn::mt172_diagnostics_settled",
    "function:fn::mt172_diagnostics_setup",
    "function:fn::mt172_diagnostics_visible",
    "function:fn::wp012_palmistry_earlier_custodian",
    "function:fn::wp012_palmistry_earlier_verifier",
    "function:fn::wp012_palmistry_import_scope",
    "function:fn::wp012_palmistry_recovery_receipt",
    "function:fn::wp012_palmistry_registration_custodian",
    "function:fn::wp012_palmistry_registration_grant",
    "function:fn::wp012_palmistry_registration_receipt",
    "function:fn::wp012_palmistry_registration_resource",
    "function:fn::wp012_palmistry_registration_scope",
    "function:fn::wp012_palmistry_reserved_event",
    "function:fn::wp012_palmistry_retirement_receipt",
    "function:fn::wp012_palmistry_verifier_retirement",
    "index:workspace_diagnostics_approvals:mt172_diagnostics_approval_grant",
    "index:workspace_diagnostics_requests:mt172_diagnostics_request_grant",
    "index:workspace_diagnostics_requests:mt172_diagnostics_request_workspace",
    "table:first_owner_diagnostics",
    "table:workspace_diagnostics_approvals",
    "table:workspace_diagnostics_requests",
    // MT-172 round 52: the right to one block of a search.
    "function:fn::wp012_search_block_read",
];

const REVISION_172_PRODUCTION_CATALOG_ADDITIONS: &[&str] = &[
    "function:fn::wp012_cloud_revocation_cleanup_event",
    "function:fn::wp012_cloud_revocation_cleanup_projection",
    "function:fn::wp012_cloud_revocation_cleanup_transition",
    "function:fn::wp012_cloud_revocation_cleanup_witness",
    "function:fn::wp012_model_lane_run_create_access",
    "function:fn::wp012_model_lane_run_create_receipt",
    "function:fn::wp012_model_lane_run_create_projection",
    "function:fn::wp012_model_lane_lane_create_access",
    "function:fn::wp012_model_lane_lane_create_receipt",
    "function:fn::wp012_model_lane_lane_create_projection",
    "function:fn::wp012_model_lane_lane_runs",
    "function:fn::wp012_model_lane_crdt_document_key",
    "function:fn::wp012_model_lane_crdt_document_operation",
    "function:fn::wp012_model_lane_crdt_document_receipt",
    "function:fn::wp012_model_lane_crdt_document_projection",
    // MT-172 batch-01: G02 D1 and DX-172-PAYLOAD-BINDING-PAIR-01 (SR2-01).
    "function:fn::wp012_model_lane_navigation_without_sender",
    "function:fn::wp012_model_lane_message_payload_pair",
    // MT-172 round 52: the own content of a context handoff.
    "field:model_lane_authority:navigation_source_input.context",
    // MT-172 round 52: the rows of a run that name a bundle or an artifact.
    "function:fn::wp012_model_lane_navigation_naming_rows",
    // MT-172 round 52: the first event of a lane, also after its end.
    "function:fn::wp012_model_lane_launch_event",
    // MT-172 round 52: the default model that an earlier login chose.
    "function:fn::wp012_model_registry_prior_selection",
    // MT-172 round 52: the hit that a search receipt names for a stored hit.
    "function:fn::wp012_search_hit",
    // MT-172 part A1: the clean-up after a crash.
    "table:wp012_runtime_instance_seen_dead",
    "field:wp012_runtime_instance_seen_dead:runtime_instance_id",
    "field:wp012_runtime_instance_seen_dead:host_scope_sha256",
    "field:wp012_runtime_instance_seen_dead:seen_dead_at",
    "field:wp012_runtime_instance_seen_dead:proof",
    "function:fn::wp012_process_end_proven",
    "function:fn::wp012_cleanup_stop",
    "function:fn::wp012_cleanup_stop_word",
    "function:fn::wp012_cleanup_access",
    "function:fn::wp012_cleanup_owner",
    "function:fn::wp012_cleanup_fenced",
    "function:fn::wp012_cleanup_receipt_key",
    "function:fn::wp012_cleanup_same_stop",
    "function:fn::wp012_cleanup_proof",
    "function:fn::wp012_model_lane_cleanup_end",
    "function:fn::wp012_cleanup_events_stored",
    "function:fn::wp012_cleanup_events_only",
    "function:fn::wp012_cleanup_receipt_step",
    "function:fn::wp012_cleanup_event",
    "function:fn::wp012_cleanup_content",
    "function:fn::wp012_cleanup_row",
    // MT-172 round 52: the database writes the hits of a search and asks for all of them at once.
    "event:loom_search_result_sets:wp012_search_result_set_hits",
    "function:fn::wp012_search_hits_stored",
    // MT-172 part B0: the list of earlier runs of a person.
    "table:model_lane_run_summary",
    "field:model_lane_run_summary:record_kind",
    "field:model_lane_run_summary:aggregate_id",
    "field:model_lane_run_summary:owner_account_id",
    "field:model_lane_run_summary:actor_principal_id",
    "field:model_lane_run_summary:access_space_id",
    "field:model_lane_run_summary:workspace_id",
    "field:model_lane_run_summary:earlier_session_id",
    "field:model_lane_run_summary:process_uuid",
    "field:model_lane_run_summary:run_key",
    "field:model_lane_run_summary:state",
    "field:model_lane_run_summary:event_seq",
    "field:model_lane_run_summary:created_at",
    "field:model_lane_run_summary:shown",
    "index:model_lane_run_summary:model_lane_run_summary_person",
    "index:model_lane_run_summary:model_lane_run_summary_run",
    "function:fn::wp012_run_summary",
    "function:fn::wp012_own_earlier_row",
    "function:fn::wp012_cut_off_access",
    "function:fn::wp012_run_cut_off",
    "function:fn::wp012_lane_cut_off",
    "function:fn::wp012_earlier_chat_summary",
    "event:model_lane_authority:wp012_run_summary_follow",
    // MT-172 round 52: the text of an own chat of another login.
    "function:fn::wp012_earlier_chat_message",
    // MT-172: the registration of a running crash watcher.
    "function:fn::wp012_palmistry_registration_signin_scope",
    "index:palmistry_watcher_adoption:palmistry_watcher_adoption_process_unique",
];

// Both revision-166 inventories predate the shared additions in 172 and 173.
// Keep each identity in sequence so a duplicate fails the second removal.
static REVISION_173_SHARED_CATALOG_ADDITIONS: std::sync::LazyLock<Vec<String>> =
    std::sync::LazyLock::new(|| {
        revision172::ADDED
            .iter()
            .map(|header| catalog_identity(header).expect("revision 173 declaration header"))
            .collect()
    });

fn revision_172_catalog_additions(production: bool) -> impl Iterator<Item = &'static str> {
    let module_additions = if production {
        REVISION_172_PRODUCTION_CATALOG_ADDITIONS
    } else {
        &[]
    };
    REVISION_172_SHARED_CATALOG_ADDITIONS
        .iter()
        .chain(module_additions)
        .copied()
        .chain(
            REVISION_173_SHARED_CATALOG_ADDITIONS
                .iter()
                .map(String::as_str),
        )
}

fn routing_predecessor_catalog_sha256(production: bool) -> Result<String, SurrealStorageError> {
    let entries = if production { production_catalog_entries() } else { compiled_schema_catalog_entries() };
    let mut entries = entries.map_err(SurrealStorageError::TransactionWorker)?
        .into_iter().collect::<BTreeSet<_>>();
    let routing_additions = if production { ROUTING_CATALOG_ADDITIONS } else { &[] };
    for identity in std::iter::once(revision168::EVENT_IDENTITY)
        .chain(routing_additions.iter().copied())
        .chain(revision_172_catalog_additions(production))
    {
        if !entries.remove(identity) {
            return Err(SurrealStorageError::TransactionWorker(format!("routing catalog delta identity missing: {identity}")));
        }
    }
    Ok(compute_catalog_hash(&entries.into_iter().collect::<Vec<_>>()))
}
fn production_declaration_headers(source: &str) -> Result<Vec<String>, String> {
    let mut declarations = Vec::new();
    let source = source.replace(";DEFINE", ";\nDEFINE");
    let mut lines = source.lines();
    while let Some(raw) = lines.next() {
        let mut declaration = raw.trim().to_owned();
        if declaration.split_whitespace().next() != Some("DEFINE") { continue; }
        loop {
            let header = declaration.split_whitespace().collect::<Vec<_>>();
            if header.first() != Some(&"DEFINE") || !matches!(header.get(1).copied(), Some("FIELD" | "INDEX" | "EVENT")) { break; }
            let mut rest = &header[2..];
            if rest.starts_with(&["OVERWRITE"]) { rest = &rest[1..]; }
            else if rest.starts_with(&["IF", "NOT", "EXISTS"]) { rest = &rest[3..]; }
            if rest.is_empty() { return Err(format!("missing declaration name: {declaration}")); }
            if rest.len() > 1 && rest[1] != "ON" { return Err(format!("invalid declaration header: {declaration}")); }
            let table_index = if rest.get(2) == Some(&"TABLE") { 3 } else { 2 };
            if let Some(table) = rest.get(table_index) {
                let table = table.trim_end_matches(';');
                if table.is_empty() || matches!(table, "TABLE" | "ON" | "TYPE" | "WHEN" | "THEN" | "PERMISSIONS" | "DEFINE") {
                    return Err(format!("missing declaration table: {declaration}"));
                }
                break;
            }
            let needs_on = rest.len() == 1;
            let continuation = loop {
                let next = lines.next().ok_or_else(|| format!("incomplete declaration: {declaration}"))?.trim();
                if !next.is_empty() && !next.starts_with("--") { break next; }
            };
            let first = continuation.split_whitespace().next().unwrap_or("");
            if first == "DEFINE" || (needs_on && first != "ON")
                || (!needs_on && matches!(first, "TYPE" | "WHEN" | "THEN" | "PERMISSIONS" | "ASSERT" | "VALUE" | "DEFAULT")) {
                return Err(format!("invalid declaration continuation: {declaration} / {continuation}"));
            }
            declaration.push(' ');
            declaration.push_str(continuation);
        }
        declarations.push(declaration);
    }
    Ok(declarations)
}

fn catalog_identity(declaration: &str) -> Result<String, String> {
    let tokens = declaration.split_whitespace().collect::<Vec<_>>();
    if tokens.first() != Some(&"DEFINE") {
        return Err(format!("invalid catalog declaration: {declaration}"));
    }
    let kind = tokens.get(1).ok_or("missing DEFINE kind")?;
    let mut rest = &tokens[2..];
    if rest.starts_with(&["OVERWRITE"]) {
        rest = &rest[1..];
    } else if rest.starts_with(&["IF", "NOT", "EXISTS"]) {
        rest = &rest[3..];
    }
    let name = rest
        .first()
        .ok_or("missing DEFINE name")?
        .trim_end_matches(';');
    Ok(match *kind {
        "TABLE" => format!("table:{name}"),
        "FIELD" | "INDEX" | "EVENT" => {
            if rest.get(1) != Some(&"ON") {
                return Err(format!("invalid catalog declaration: {declaration}"));
            }
            let table = if rest.get(2) == Some(&"TABLE") {
                rest.get(3)
            } else {
                rest.get(2)
            }
            .ok_or("missing declaration table")?
            .trim_end_matches(';');
            format!("{}:{table}:{name}", kind.to_ascii_lowercase())
        }
        "FUNCTION" => format!("function:{}", declarative_function_name(name)?),
        "SEQUENCE" | "ACCESS" | "ANALYZER" | "PARAM" => {
            format!("{}:{name}", kind.to_ascii_lowercase())
        }
        _ => {
            return Err(format!(
                "unsupported production catalog declaration: {declaration}"
            ))
        }
    })
}

fn production_catalog_entries() -> Result<Vec<String>, String> {
    let mut entries = compiled_schema_catalog_entries()?.into_iter().collect::<BTreeSet<_>>();
    for (_, source) in production_schema_sources().into_iter().skip(1) {
        for declaration in production_declaration_headers(source)? {
            entries.insert(catalog_identity(&declaration)?);
        }
    }
    Ok(entries.into_iter().collect())
}

fn production_catalog_sha256() -> Result<String, SurrealStorageError> {
    production_catalog_entries().map(|entries| compute_catalog_hash(&entries))
        .map_err(SurrealStorageError::TransactionWorker)
}

fn has_production_identity(state: &SchemaState, config: &SurrealStorageConfig) -> bool {
    state.version == SCHEMA_VERSION && state.revision == SCHEMA_REVISION
        && state.target_revision == SCHEMA_REVISION
        && state.namespace == config.namespace() && state.database == config.database()
        && state.source_manifest_sha256 == production_source_sha256()
}

pub(super) fn is_production_report(report: &SchemaBootstrapReport) -> bool {
    report.source_manifest_sha256 == production_source_sha256()
}

async fn inspect_production_schema(database: &SurrealAdminContext<'_>) -> Result<ObservedSchema, SurrealStorageError> {
    let observed = read_schema_catalog(database).await?;
    let entries = production_catalog_entries().map_err(SurrealStorageError::TransactionWorker)?;
    let expected_tables = entries.iter().filter_map(|entry| entry.strip_prefix("table:").map(str::to_owned)).collect::<Vec<_>>();
    if observed.table_names != expected_tables {
        return fail_closed(database, format!("HANDSHAKE_SURREAL_PRODUCTION_TABLE_SET_MISMATCH: expected={expected_tables:?}; observed={:?}", observed.table_names)).await;
    }
    let Some((expected_info, expected_fields, expected_indexes)) = ROUTING_SUCCESSOR_PRODUCTION_INFO else {
        return fail_closed(database, format!("HANDSHAKE_SURREAL_PRODUCTION_INFO_UNMEASURED: observed={}; fields={}; indexes={}; source={}; inventory={}", observed.info_fingerprint_sha256, observed.fields_defined, observed.indexes_defined, production_source_sha256(), production_catalog_sha256()?)).await;
    };
    if observed.info_fingerprint_sha256 != expected_info || observed.fields_defined != expected_fields || observed.indexes_defined != expected_indexes {
        return fail_closed(database, format!("HANDSHAKE_SURREAL_PRODUCTION_CATALOG_MISMATCH: expected={expected_info}; observed={}; fields={}; indexes={}", observed.info_fingerprint_sha256, observed.fields_defined, observed.indexes_defined)).await;
    }
    Ok(observed)
}

async fn verify_production_module_receipts(database: &SurrealAdminContext<'_>) -> Result<(), SurrealStorageError> {
    super::model_lane::verify_schema_receipt(database).await?;
    verify_other_production_module_receipts(database).await
}

async fn verify_other_production_module_receipts(database: &SurrealAdminContext<'_>) -> Result<(), SurrealStorageError> {
    super::cloud_model_lane::verify_schema_receipt(database).await?;
    super::palmistry::verify_schema_receipt(database).await?;
    super::swarm_outbox::verify_schema_receipt(database).await?;
    super::workspace_settings::verify_schema_receipt(database).await?;
    Ok(())
}

// Called before any reopen DDL: unknown/partial composed catalogs cannot be
// repaired or enrolled by running OVERWRITE installers first.
async fn production_reopen_report(storage: &SurrealStorage) -> Result<Option<SchemaBootstrapReport>, SurrealStorageError> {
    storage.with_admin_operation(|database| Box::pin(async move {
        let observed = read_schema_catalog(&database).await?;
        if !observed.table_names.iter().any(|name| name == BOOTSTRAP_STATE_TABLE) { return Ok(None); }
        let mut response = database.query(format!("SELECT * FROM ONLY {BOOTSTRAP_STATE_ID};")).await?;
        let state: Option<SchemaState> = response.take(0)?;
        let Some(mut state) = state else { return Ok(None); };
                if revision175::recognizes(&state, true, &database.config)
                    || revision174::recognizes(&state, true, &database.config)
                    || revision173::recognizes(&state, true, &database.config)
                    || revision172::recognizes(&state, true, &database.config)
            || revision171::recognizes(&state, true, &database.config)
            || revision170::recognizes(&state, true, &database.config)
            || revision169::recognizes(&state, true, &database.config)
            || revision168::recognizes(&state, true, &database.config)
            || state.is_exact_pre_member_password_policy(true, &database.config)
        {
            verify_compiled_manifest(&database).await?;
            let observed = upgrade_workspace_claim_predecessor(&database, &state, observed, true).await?;
            let complete = read_context_and_state(&database).await?.ok_or_else(||
                SurrealStorageError::TransactionWorker("Workspace claim production successor receipt missing".to_owned()))?;
            return Ok(Some(build_schema_report(
                complete, observed, SchemaBootstrapOutcome::UpgradedSupportedPredecessor, 10,
            )));
        }
        if state.is_exact_pre_routing(true, &database.config) {
            verify_compiled_manifest(&database).await?;
            let observed = upgrade_pre_routing(&database, &state, true).await?;
            let complete = read_context_and_state(&database).await?
                .ok_or_else(|| SurrealStorageError::TransactionWorker("Routing production successor receipt missing".to_owned()))?;
            return Ok(Some(build_schema_report(complete, observed,
                SchemaBootstrapOutcome::UpgradedSupportedPredecessor, 10)));
        }
        if state.is_exact_pre_member_enrollment(true, &database.config) {
            verify_compiled_manifest(&database).await?;
            let observed = upgrade_pre_member_enrollment(&database, &state, true).await?;
            let complete = read_context_and_state(&database).await?
                .ok_or_else(|| SurrealStorageError::TransactionWorker("Member production successor receipt missing".to_owned()))?;
            return Ok(Some(build_schema_report(complete, observed,
                SchemaBootstrapOutcome::UpgradedSupportedPredecessor, 10)));
        }
        if state.is_exact_pre_argus_receipt(true, &database.config) {
            verify_compiled_manifest(&database).await?;
            let observed = upgrade_pre_argus_receipt(&database, &state, true).await?;
            let complete = read_context_and_state(&database).await?
                .ok_or_else(|| SurrealStorageError::TransactionWorker("Argus production successor receipt missing".to_owned()))?;
            return Ok(Some(build_schema_report(complete, observed,
                SchemaBootstrapOutcome::UpgradedSupportedPredecessor, 10)));
        }
        if !has_production_identity(&state, &database.config) { return Ok(None); }
        let observed = inspect_production_schema(&database).await?;
        verify_production_module_receipts(&database).await?;
        // Resume only an already complete, independently pinned FINAL catalog.
        // A partial installation cannot reach this CAS; no DDL is replayed.
        if state.generated_surql_sha256 == production_generated_sha256()
            && state.apply_state == "schema_applied" && state.info_fingerprint_sha256 == PENDING_SCHEMA_INFO_SHA256 {
            finalize_schema_state_bound(&database, FinalizeBindings {
                schema_version: state.version.clone(), schema_revision: state.revision,
                namespace: state.namespace.clone(), database: state.database.clone(),
                source_manifest_sha256: state.source_manifest_sha256.clone(), generated_surql_sha256: state.generated_surql_sha256.clone(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(), info_fingerprint_sha256: observed.info_fingerprint_sha256.clone(),
            }).await?;
            state = read_context_and_state(&database).await?
                .ok_or_else(|| SurrealStorageError::TransactionWorker("production finalized receipt missing".to_owned()))?;
        }
        if !has_production_identity(&state, &database.config) || state.generated_surql_sha256 != production_generated_sha256() || state.apply_state != "complete"
            || state.info_fingerprint_sha256 != observed.info_fingerprint_sha256 {
            return fail_closed(&database, "HANDSHAKE_SURREAL_PRODUCTION_RECEIPT_MISMATCH".to_owned()).await;
        }
        Ok(Some(build_schema_report(state, observed, SchemaBootstrapOutcome::ReusedExactCurrent, 10)))
    })).await
}

pub(super) async fn begin_production_schema(storage: &SurrealStorage) -> Result<(), SurrealStorageError> {
    storage.with_admin_operation(|database| Box::pin(async move {
        if ROUTING_SUCCESSOR_PRODUCTION_INFO.is_none() {
            return fail_closed(&database, "HANDSHAKE_SURREAL_ROUTING_SUCCESSOR_PRODUCTION_INFO_UNMEASURED".to_owned()).await;
        }
        let state = read_context_and_state(&database).await?;
        if !state.as_ref().is_some_and(|state| state.is_exact_current(&database.config)) {
            return fail_closed(&database, "HANDSHAKE_SURREAL_PRODUCTION_BASE_RECEIPT_MISMATCH".to_owned()).await;
        }
        let observed = inspect_schema(&database).await?;
        verify_expected_info_fingerprint(&database, &observed).await?;
        database.query_bound(r#"
BEGIN TRANSACTION;
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;
IF $current.version != $schema_version OR $current.revision != $schema_revision
 OR $current.target_revision != $schema_revision OR $current.namespace != $namespace OR $current.database != $database
 OR $current.source_manifest_sha256 != $base_source OR $current.generated_surql_sha256 != $base_generated
 OR $current.info_fingerprint_sha256 != $base_info OR $current.apply_state != 'complete'
{ THROW 'HANDSHAKE_SURREAL_PRODUCTION_BASE_CHANGED'; };
UPDATE ONLY handshake_schema_state:primary SET source_manifest_sha256 = $source,
 generated_surql_sha256 = $catalog, info_fingerprint_sha256 = $pending, apply_state = 'schema_applied', updated_at = time::now();
COMMIT TRANSACTION;
"#, ProductionBeginBindings {
            schema_version: SCHEMA_VERSION.to_owned(), schema_revision: SCHEMA_REVISION,
            namespace: database.config.namespace().to_owned(), database: database.config.database().to_owned(),
            base_source: SCHEMA_LINEAGE_SHA256.to_owned(), base_generated: GENERATED_SURREALQL_SHA256.to_owned(),
            base_info: ROUTING_SUCCESSOR_BASE_INFO.ok_or_else(|| SurrealStorageError::TransactionWorker("routing successor base INFO unmeasured".to_owned()))?.to_owned(), source: production_source_sha256(),
            catalog: production_generated_sha256(), pending: PENDING_SCHEMA_INFO_SHA256.to_owned(),
        }).await?;
        Ok(())
    })).await
}

#[derive(SurrealValue)]
struct ProductionBeginBindings {
    schema_version: String, schema_revision: i64, namespace: String, database: String,
    base_source: String, base_generated: String, base_info: String,
    source: String, catalog: String, pending: String,
}

pub(super) async fn finish_production_schema(storage: &SurrealStorage, outcome: SchemaBootstrapOutcome) -> Result<SchemaBootstrapReport, SurrealStorageError> {
    storage.with_admin_operation(move |database| Box::pin(async move {
        let state = read_context_and_state(&database).await?
            .ok_or_else(|| SurrealStorageError::TransactionWorker("production receipt missing".to_owned()))?;
        if !has_production_identity(&state, &database.config) || state.generated_surql_sha256 != production_generated_sha256()
            || state.apply_state != "schema_applied" || state.info_fingerprint_sha256 != PENDING_SCHEMA_INFO_SHA256 {
            return fail_closed(&database, "HANDSHAKE_SURREAL_PRODUCTION_PENDING_RECEIPT_MISMATCH".to_owned()).await;
        }
        let observed = inspect_production_schema(&database).await?;
        verify_production_module_receipts(&database).await?;
        finalize_schema_state_bound(&database, FinalizeBindings {
            schema_version: state.version.clone(), schema_revision: state.revision,
            namespace: state.namespace.clone(), database: state.database.clone(),
            source_manifest_sha256: state.source_manifest_sha256.clone(), generated_surql_sha256: state.generated_surql_sha256.clone(),
            pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(), info_fingerprint_sha256: observed.info_fingerprint_sha256.clone(),
        }).await?;
        let complete = read_context_and_state(&database).await?
            .ok_or_else(|| SurrealStorageError::TransactionWorker("production finalized receipt missing".to_owned()))?;
        if complete.apply_state != "complete" || !has_production_identity(&complete, &database.config)
            || complete.generated_surql_sha256 != state.generated_surql_sha256
            || complete.info_fingerprint_sha256 != observed.info_fingerprint_sha256 {
            return fail_closed(&database, "HANDSHAKE_SURREAL_PRODUCTION_FINALIZED_RECEIPT_MISMATCH".to_owned()).await;
        }
        Ok(build_schema_report(complete, observed, outcome, 10))
    })).await
}

/// Installs the sole declarative Surreal schema or verifies an exact-current schema.
///
/// V1 fails closed for every lower, divergent, or unknown lineage. One exact allowlisted
/// predecessor is upgraded transactionally from its retired registry field to the declarative
/// `schema_source` field; no deleted migration file is read or executed. The sole resumable
/// incomplete state is the exact-current `schema_applied` receipt written after committed DDL or
/// predecessor upgrade (on a fresh store it commits in a final short transaction after every
/// index; an interrupted fresh bootstrap resumes through
/// [`definitions_committed_without_receipt`]). It is finalized only after complete live INFO
/// matches the compiled fingerprint. A process-wide mutex serializes callers; each transaction
/// rechecks durable state before mutation. Exact-current restarts return before executing any
/// `OVERWRITE` statement.
///
/// MT-154 hardening: the whole bootstrap (mutex wait included) runs under
/// [`BOOTSTRAP_WATCHDOG`]; a bootstrap that never returns (observed: the commit coordinator blocked
/// in the OS file flush) becomes [`SurrealStorageError::BootstrapStalled`] instead of a silent hang.
/// The sync mode is unchanged.
pub async fn bootstrap_schema(
    storage: &SurrealStorage,
) -> Result<SchemaBootstrapReport, SurrealStorageError> {
    bounded_bootstrap(BOOTSTRAP_WATCHDOG, async {
        if let Some(report) = production_reopen_report(storage).await? { return Ok(report); }
        bootstrap_schema_unbounded(storage).await
    }).await
}

/// Generous on purpose: the fresh bootstrap is ~4,500 statements, and too-tight engine deadlines
/// already broke it on loaded disks (storage/surreal.rs, DEFAULT_ENGINE_QUERY_TIMEOUT notes). A
/// healthy bootstrap finishes far below this bound; only a stalled one reaches it.
pub(super) const BOOTSTRAP_WATCHDOG: std::time::Duration = std::time::Duration::from_secs(900);

pub(super) async fn bounded_bootstrap<T>(
    limit: std::time::Duration,
    bootstrap: impl std::future::Future<Output = Result<T, SurrealStorageError>>,
) -> Result<T, SurrealStorageError> {
    match tokio::time::timeout(limit, bootstrap).await {
        Ok(result) => result,
        Err(_elapsed) => {
            tracing::error!(
                target: "handshake_core",
                waited_ms = limit.as_millis() as u64,
                "schema bootstrap stalled (possible OS flush stall)"
            );
            Err(SurrealStorageError::BootstrapStalled {
                waited_ms: limit.as_millis(),
            })
        }
    }
}

async fn bootstrap_schema_unbounded(
    storage: &SurrealStorage,
) -> Result<SchemaBootstrapReport, SurrealStorageError> {
    let _bootstrap_guard = BOOTSTRAP_MUTEX.lock().await;
    let report = storage
        .with_admin_operation(|database| {
            Box::pin(async move {
                verify_compiled_manifest(&database).await?;
                let bindings = || BootstrapBindings {
                    schema_version: SCHEMA_VERSION.to_owned(),
                    schema_revision: SCHEMA_REVISION,
                    namespace: database.config.namespace().to_owned(),
                    database: database.config.database().to_owned(),
                    source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                    generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                };
                let script = fresh_bootstrap_script(SCHEMA).map_err(|reason| {
                    SurrealStorageError::TransactionWorker(format!(
                        "HANDSHAKE_SURREAL_BOOTSTRAP_SCRIPT_INVALID: {reason}"
                    ))
                })?;
                // A crash after the definitions transaction committed but before the receipt
                // transaction did leaves the exact compiled table set with no receipt row. Only
                // that state resumes: the index statements, the post-transaction statements (all
                // OVERWRITE) and the receipt re-run, then the schema_applied resume path below
                // verifies the complete live INFO fingerprint before finalizing.
                if definitions_committed_without_receipt(&database).await? {
                    database
                        .query_bound(script.indexes_and_rest.clone(), bindings())
                        .await?;
                }
                let existing = read_context_and_state(&database).await?;
                let mut verified_observed = None;
                let outcome = match existing {
                    None => {
                        // The table/field/function transaction must commit before any index is
                        // defined: a failed first transaction (e.g. the not-empty guard) never
                        // reaches an index statement.
                        database
                            .query_bound(script.definitions, bindings())
                            .await?;
                        database.query_bound(script.indexes_and_rest, bindings()).await?;
                        let applied_state = match read_context_and_state(&database).await? {
                            Some(state) if state.is_schema_applied_current(&database.config) => state,
                            Some(state) => {
                                return fail_closed(
                                    &database,
                                    format!(
                                        "HANDSHAKE_SURREAL_SCHEMA_APPLY_STATE_MISMATCH: {state:?}"
                                    ),
                                )
                                .await;
                            }
                            None => {
                                return fail_closed(
                                    &database,
                                    "HANDSHAKE_SURREAL_SCHEMA_APPLY_STATE_MISSING".to_owned(),
                                )
                                .await;
                            }
                        };
                        ensure_knowledge_schema_registry(&database).await?;
                        let observed = inspect_schema(&database).await?;
                        verify_expected_info_fingerprint(&database, &observed).await?;
                        finalize_schema_state(
                            &database,
                            &applied_state,
                            &observed.info_fingerprint_sha256,
                        )
                        .await?;
                        verified_observed = Some(observed);
                        SchemaBootstrapOutcome::InstalledFresh
                    }
                    Some(state) if state.is_schema_applied_current(&database.config) => {
                        ensure_knowledge_schema_registry(&database).await?;
                        let observed = inspect_schema(&database).await?;
                        verify_expected_info_fingerprint(&database, &observed).await?;
                        finalize_schema_state(
                            &database,
                            &state,
                            &observed.info_fingerprint_sha256,
                        )
                        .await?;
                        verified_observed = Some(observed);
                        SchemaBootstrapOutcome::ResumedCurrentApply
                    }
                    Some(state) if state.is_exact_current(&database.config) => {
                        ensure_knowledge_schema_registry(&database).await?;
                        SchemaBootstrapOutcome::ReusedExactCurrent
                    }
                    Some(state) if revision175::recognizes(&state, false, &database.config)
                        || revision174::recognizes(&state, false, &database.config)
                        || revision173::recognizes(&state, false, &database.config)
                        || revision172::recognizes(&state, false, &database.config)
                        || revision171::recognizes(&state, false, &database.config)
                        || revision170::recognizes(&state, false, &database.config)
                        || revision169::recognizes(&state, false, &database.config)
                        || revision168::recognizes(&state, false, &database.config)
                        || state.is_exact_pre_member_password_policy(false, &database.config) =>
                    {
                        let predecessor = read_schema_catalog(&database).await?;
                        verified_observed = Some(upgrade_workspace_claim_predecessor(
                            &database, &state, predecessor, false,
                        ).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_routing(false, &database.config) => {
                        verified_observed = Some(upgrade_pre_routing(&database, &state, false).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_member_enrollment(false, &database.config) => {
                        verified_observed = Some(upgrade_pre_member_enrollment(&database, &state, false).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_argus_receipt(false, &database.config) => {
                        verified_observed = Some(upgrade_pre_argus_receipt(&database, &state, false).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_mt168_lookup_revision(&database.config) => {
                        verified_observed =
                            Some(upgrade_pre_mt168_lookup_revision(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_mt170_identity_revision(&database.config) => {
                        verified_observed =
                            Some(upgrade_pre_mt170_identity_revision(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_indexed_grant_current(&database.config) => {
                        verified_observed =
                            Some(upgrade_pre_indexed_grant_current(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_document_grant_current(&database.config) => {
                        verified_observed =
                            Some(upgrade_pre_document_grant_current(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_standalone_loom_update_current(&database.config) => {
                        verified_observed =
                            Some(upgrade_pre_standalone_loom_update_current(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_canvas_receipt_current(&database.config) => {
                        verified_observed =
                            Some(upgrade_pre_canvas_receipt_current(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_account_setup(&database.config) => {
                        verified_observed = Some(upgrade_pre_account_setup(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_mt141_current(&database.config) => {
                        verified_observed =
                            Some(upgrade_pre_mt141_current(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_mt150_current(&database.config) => {
                        verified_observed =
                            Some(upgrade_pre_mt150_current(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_mt109_current(&database.config) => {
                        verified_observed = Some(upgrade_pre_mt109_current(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_supported_predecessor(&database.config) => {
                        verified_observed =
                            Some(upgrade_supported_predecessor(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_mt142_current(&database.config) => {
                        verified_observed =
                            Some(upgrade_pre_mt142_current(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_mt151_current(&database.config) => {
                        verified_observed =
                            Some(upgrade_pre_mt151_current(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) if state.is_exact_pre_mt152_current(&database.config) => {
                        verified_observed =
                            Some(upgrade_pre_mt152_current(&database, &state).await?);
                        SchemaBootstrapOutcome::UpgradedSupportedPredecessor
                    }
                    Some(state) => {
                        return fail_closed(
                            &database,
                            format!(
                                "HANDSHAKE_SURREAL_SCHEMA_UNSUPPORTED_LINEAGE: observed={state:?}; expected_revision={SCHEMA_REVISION}"
                            ),
                        )
                        .await;
                    }
                };

                let state = match read_context_and_state(&database).await? {
                    Some(state) if state.is_exact_current(&database.config) => state,
                    Some(state) => {
                        return fail_closed(
                            &database,
                            format!(
                                "HANDSHAKE_SURREAL_SCHEMA_POST_APPLY_STATE_MISMATCH: {state:?}"
                            ),
                        )
                        .await;
                    }
                    None => {
                        return fail_closed(
                            &database,
                            "HANDSHAKE_SURREAL_SCHEMA_POST_APPLY_STATE_MISSING".to_owned(),
                        )
                        .await;
                    }
                };

                match verified_observed {
                    Some(observed) => {
                        report_from_observed(&database, state, observed, outcome)
                            .await
                    }
                    None => observe_schema(&database, state, outcome).await,
                }
            })
        })
        .await?;
    tracing::info!(
        target: "handshake_core",
        schema_bootstrap_outcome = report.outcome.as_str(),
        schema_version = %report.schema_version,
        generated_surql_sha256 = %report.generated_surql_sha256,
        info_fingerprint_sha256 = %report.info_fingerprint_sha256,
        "surreal_schema_bootstrap_complete"
    );
    Ok(report)
}

pub fn compute_generated_surql_sha256() -> String {
    sha256_hex(SCHEMA.as_bytes())
}

pub fn compute_declarative_schema_catalog_sha256() -> Result<String, String> {
    compiled_schema_catalog_entries().map(|entries| compute_catalog_hash(&entries))
}

pub fn compute_knowledge_schema_registry_seed_sha256() -> String {
    sha256_hex(KNOWLEDGE_SCHEMA_REGISTRY_SEED.as_bytes())
}

fn compiled_schema_catalog_entries() -> Result<Vec<String>, String> {
    handshake_storage_support::compiled_schema_catalog_entries::compiled_schema_catalog_entries(
        SCHEMA,
        &TABLE_NAMES,
        (
            TABLE_DEFINITION_COUNT,
            AUTHORED_FIELD_DEFINITION_COUNT,
            INDEX_DEFINITION_COUNT,
            EVENT_DEFINITION_COUNT,
            VIEW_DEFINITION_COUNT,
            SEQUENCE_DEFINITION_COUNT,
            ACCESS_DEFINITION_COUNT,
            FUNCTION_DEFINITION_COUNT,
        ),
    )
}

fn resource_authority_schema_blocks() -> Vec<&'static str> {
    let blocks = SCHEMA
        .split("-- MT109_AUTHORITY_BEGIN\n")
        .skip(1)
        .map(|tail| {
            tail.split_once("\n-- MT109_AUTHORITY_END")
                .expect("canonical authority block has an end marker")
                .0
        })
        .collect::<Vec<_>>();
    assert_eq!(
        blocks.len(),
        14,
        "canonical schema must contain all fourteen authority blocks"
    );
    assert!(
        blocks.iter().all(|block| !block.trim().is_empty()),
        "authority blocks must not be empty"
    );
    blocks
}

pub(super) fn resource_authority_schema_statements() -> String {
    format!(
        "{}\n{}",
        resource_authority_schema_blocks().join("\n"),
        RECORD_USER_PRODUCER_BLOCK
    )
}

/// The bounded grant query follows resource, session, account, principal and
/// space links. Include their SELECT permission functions without installing
/// the feature tables or changing the production upgrade statements.
pub(super) fn bounded_resource_authority_schema_statements() -> String {
    let mut statements = resource_authority_schema_statements();
    statements.push_str(mt154_authority_function_block());
    for name in [
        "wp012_member_recipient_actor",
        "wp012_member_recipient_auth_row",
        "wp012_member_recipient_metadata",
        "wp012_member_target_metadata",
        "wp012_member_redemption_identity_read",
        "wp012_member_redemption_password_read",
        "wp012_member_revoke_read",
        "wp012_member_revoke_metadata",
        "wp012_member_admin_metadata",
        "wp012_member_parent_metadata",
        "wp012_artifact_workspace_create",
        "wp012_artifact_resource_create",
        "wp012_artifact_resource_read",
        "wp012_resource_grant_holder_read",
    ] {
        statements.push_str(schema_function_definition(name));
        statements.push('\n');
    }
    statements
}

/// The MT-154 authority block of the compiled SCHEMA (functions only, e.g. fn::mt154_workspace_receipt)
/// that the C4 kernel_event_ledger / Atelier / job permissions call. Bounded authority schemas append it
/// so a permission branch that reaches one of these functions evaluates instead of erroring.
pub(super) fn mt154_authority_function_block() -> &'static str {
    let start = SCHEMA
        .find(MT154_AUTHORITY_BLOCK_BEGIN)
        .expect("canonical schema carries the MT-154 authority block");
    let end = SCHEMA[start..]
        .find(MT154_AUTHORITY_BLOCK_END)
        .map(|offset| start + offset + MT154_AUTHORITY_BLOCK_END.len())
        .expect("MT-154 authority block must terminate");
    &SCHEMA[start..end]
}

fn resource_authority_upgrade_statements() -> String {
    format!(
        "{}\n{}",
        resource_authority_schema_statements(),
        MT109_LOOM_SOURCE_BACKFILL
    )
}

/// Every lineage older than the MT-109 pin receives the MT-109 authority delta AND the MT-150
/// `loom_edges` receipt binding in its own upgrade transaction, because the finalize gate pins
/// the current fingerprint (which includes both).
fn post_mt109_upgrade_statements() -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        // Later deltas build both indexes. Replaying either here races the
        // provisional index builder inside the same upgrade transaction.
        resource_authority_upgrade_statements()
            .replacen(MT168_PROTECTED_RESOURCES_PARENT_INDEX, "", 1)
            .replacen(MT168_RESOURCE_GRANTS_RESOURCE_INDEX, "", 1),
        MT150_LOOM_EDGE_RECEIPT_UPGRADE_STATEMENTS,
        mt141_upgrade_statements(),
        mt120_document_upgrade_statements(),
        standalone_loom_update_upgrade_statement(),
        mt120_loom_receipt_upgrade_statement(),
    )
}

/// Reuse the declarative receipt function verbatim so fresh installs and every supported
/// predecessor carry the same permission predicate.
fn mt120_loom_receipt_upgrade_statement() -> String {
    const START: &str = "DEFINE FUNCTION OVERWRITE fn::wp012_exact_loom_scope(";
    const END: &str = "\nDEFINE FUNCTION OVERWRITE fn::mt120_document_receipt";
    let start = SCHEMA
        .find(START)
        .expect("current schema defines mt120 loom receipt");
    let receipt = &SCHEMA[start..];
    let end = receipt
        .find(END)
        .expect("mt120 loom receipt precedes document receipt");
    let (trace_start, trace_end) = schema_table_definition_bounds(SCHEMA, "knowledge_retrieval_traces");
    format!("{}\n{}", &receipt[..end], &SCHEMA[trace_start..trace_end])
}

/// Reuse the complete LoomBlock declaration so the current standalone-owner
/// update permission applies identically to fresh and upgraded stores.
fn standalone_loom_update_upgrade_statement() -> String {
    let (table_start, table_end) = schema_table_definition_bounds(SCHEMA, "loom_blocks");
    let (loom_event_start, loom_event_end) =
        schema_event_definition_bounds(SCHEMA, "mt109_loom_source_integrity");
    let (workspace_event_start, workspace_event_end) =
        schema_event_definition_bounds_until_next_table(
            SCHEMA,
            "mt109_workspace_reconciliation_queue",
        );
    format!(
        "{}\n{}\n{}",
        &SCHEMA[table_start..table_end],
        &SCHEMA[loom_event_start..loom_event_end],
        &SCHEMA[workspace_event_start..workspace_event_end],
    )
}

const MT109_LOOM_SOURCE_BACKFILL: &str = r#"
LET $documents = SELECT id, rich_document_id, workspace_id FROM knowledge_rich_documents;
IF array::len($documents) > 0 {
    FOR $document IN $documents {
        LET $blocks = SELECT * FROM loom_blocks
            WHERE id = type::record('loom_blocks', $document.rich_document_id) LIMIT 1;
        IF array::len($blocks) > 0 {
            LET $block = $blocks[0];
            IF $block.workspace_id != $document.workspace_id OR $block.content_type != 'note'
                OR ($block.source_rich_document_id != NONE AND $block.source_rich_document_id != $document.id) {
                THROW 'HSK-MT109-LOOM-SOURCE-IDENTITY';
            };
            UPDATE type::record('loom_blocks', $document.rich_document_id)
                SET source_rich_document_id = $document.id RETURN NONE;
        };
    };
};
"#;

fn resource_authority_core_block() -> &'static str {
    let blocks = resource_authority_schema_blocks()
        .into_iter()
        .filter(|block| {
            block
                .trim_start()
                .starts_with("DEFINE TABLE OVERWRITE local_accounts ")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        blocks.len(),
        1,
        "exactly one canonical authority core block"
    );
    assert!(blocks[0].contains("DEFINE ACCESS IF NOT EXISTS authenticated_session ON DATABASE"));
    blocks[0]
}

fn authority_catalog_names(kind: &str) -> BTreeSet<String> {
    resource_authority_core_block()
        .lines()
        .filter_map(|line| {
            let tokens = line.split_ascii_whitespace().collect::<Vec<_>>();
            match (kind, tokens.as_slice()) {
                (
                    "access",
                    ["DEFINE", "ACCESS", "IF", "NOT", "EXISTS", name, "ON", "DATABASE", ..],
                ) => Some((*name).to_owned()),
                ("function", ["DEFINE", "FUNCTION", "OVERWRITE", signature, ..]) => Some(
                    declarative_function_name(signature)
                        .expect("canonical function signature")
                        .trim_start_matches("fn::")
                        .to_owned(),
                ),
                _ => None,
            }
        })
        .collect()
}

fn compute_catalog_hash(entries: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DECLARATIVE_SCHEMA_CATALOG_DOMAIN);
    let mut sorted = entries.to_vec();
    sorted.sort();
    for identity in sorted {
        hasher.update((identity.len() as u32).to_be_bytes());
        hasher.update(identity.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

async fn verify_compiled_manifest(
    database: &SurrealAdminContext<'_>,
) -> Result<(), SurrealStorageError> {
    if ROUTING_SUCCESSOR_BASE_INFO.is_none() {
        return fail_closed(database, "HANDSHAKE_SURREAL_ROUTING_SUCCESSOR_BASE_INFO_UNMEASURED".to_owned()).await;
    }
    let catalog = match compute_declarative_schema_catalog_sha256() {
        Ok(catalog) => catalog,
        Err(reason) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_DECLARATIVE_CATALOG_INVALID: {reason}"),
            )
            .await;
        }
    };
    let generated = compute_generated_surql_sha256();
    let registry_seed = compute_knowledge_schema_registry_seed_sha256();
    let predecessor_registry = match expected_predecessor_registry_metadata() {
        Ok(rows) => compute_predecessor_registry_hash(&rows),
        Err(reason) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PREDECESSOR_REGISTRY_MANIFEST_INVALID: {reason}"),
            )
            .await;
        }
    };
    if catalog != DECLARATIVE_SCHEMA_CATALOG_SHA256
        || generated != GENERATED_SURREALQL_SHA256
        || registry_seed != KNOWLEDGE_SCHEMA_REGISTRY_SEED_SHA256
        || predecessor_registry != PREDECESSOR_KNOWLEDGE_REGISTRY_SHA256
    {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_SCHEMA_COMPILED_MANIFEST_DRIFT: catalog={catalog}; generated={generated}; knowledge_registry_seed={registry_seed}; predecessor_registry={predecessor_registry}"
            ),
        )
        .await;
    }
    Ok(())
}

async fn read_context_and_state(
    database: &SurrealAdminContext<'_>,
) -> Result<Option<SchemaState>, SurrealStorageError> {
    let mut response = database
        .query("RETURN session::ns(); RETURN session::db(); INFO FOR DB STRUCTURE;")
        .await?;
    let namespace: Option<String> = response.take(0)?;
    let namespace = match namespace {
        Some(namespace) => namespace,
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_SCHEMA_CONTEXT_NAMESPACE_MISSING".to_owned(),
            )
            .await;
        }
    };
    let selected_database: Option<String> = response.take(1)?;
    let selected_database = match selected_database {
        Some(selected_database) => selected_database,
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_SCHEMA_CONTEXT_DATABASE_MISSING".to_owned(),
            )
            .await;
        }
    };
    if namespace != database.config.namespace() || selected_database != database.config.database() {
        return Err(SurrealStorageError::ContextMismatch {
            expected_namespace: database.config.namespace().to_owned(),
            expected_database: database.config.database().to_owned(),
            actual_namespace: namespace,
            actual_database: selected_database,
        });
    }

    let database_info: SurrealValueData = response.take(2)?;
    let mut nonempty_categories = Vec::new();
    for category in DATABASE_STRUCTURE_CATEGORIES {
        let count = match array_len(&database_info, category) {
            Ok(count) => count,
            Err(reason) => return fail_closed(database, reason).await,
        };
        if count != 0 {
            nonempty_categories.push(format!("{category}={count}"));
        }
    }
    let table_names = match parse_named_array(&database_info, "tables") {
        Ok(names) => names,
        Err(reason) => return fail_closed(database, reason).await,
    };
    if !table_names.iter().any(|name| name == BOOTSTRAP_STATE_TABLE) {
        if nonempty_categories.is_empty() {
            return Ok(None);
        }
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_SCHEMA_DATABASE_NOT_EMPTY: missing_state_table; {}",
                nonempty_categories.join(",")
            ),
        )
        .await;
    }

    let mut state_response = database
        .query(format!("SELECT * FROM ONLY {BOOTSTRAP_STATE_ID};"))
        .await?;
    let state: Option<SchemaState> = state_response.take(0)?;
    match state {
        Some(state) => Ok(Some(state)),
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_SCHEMA_STATE_ROW_MISSING".to_owned(),
            )
            .await
        }
    }
}

async fn upgrade_supported_predecessor(
    database: &SurrealAdminContext<'_>,
    predecessor_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !predecessor_state.is_exact_supported_predecessor(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PREDECESSOR_UPGRADE_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    ensure_supported_predecessor_registry(database).await?;
    let predecessor_observed = read_schema_catalog(database).await?;
    if predecessor_observed.info_fingerprint_sha256 != PREDECESSOR_SCHEMA_INFO_SHA256 {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_PREDECESSOR_INFO_FINGERPRINT_MISMATCH: expected={PREDECESSOR_SCHEMA_INFO_SHA256}; observed={}",
                predecessor_observed.info_fingerprint_sha256
            ),
        )
        .await;
    }

    database
        .query_bound(
            complete_imported_schema_upgrade(r#"
BEGIN TRANSACTION;
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;
IF $current = NONE
    OR $current.version != $schema_version
    OR $current.revision != $predecessor_revision
    OR $current.target_revision != $predecessor_revision
    OR $current.namespace != $namespace
    OR $current.database != $database
    OR $current.source_manifest_sha256 != $source_manifest_sha256
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256
    OR $current.apply_state != 'complete'
{
    THROW 'HANDSHAKE_SURREAL_PREDECESSOR_UPGRADE_STATE_CHANGED';
};
DEFINE FIELD OVERWRITE schema_source ON TABLE knowledge_schema_registry TYPE string;
UPDATE knowledge_schema_registry SET schema_source = $schema_source;
REMOVE FIELD migration_file ON TABLE knowledge_schema_registry;
CREATE ONLY knowledge_schema_registry:rich_document_loom_projection_0343_state CONTENT {
    family_key: 'rich_document_loom_projection_0343_state',
    table_name: 'knowledge_rich_document_loom_projection_0343_state',
    record_family: 'Support',
    authority_class: 'support',
    schema_source: $schema_source,
    wp_id: 'WP-KERNEL-012',
    mt_id: 'MT-032'
};
DEFINE TABLE OVERWRITE knowledge_rich_document_title_anchors SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD OVERWRITE anchor_key ON TABLE knowledge_rich_document_title_anchors TYPE string ASSERT $value = record::id($this.id);
DEFINE FIELD OVERWRITE workspace_id ON TABLE knowledge_rich_document_title_anchors TYPE record<workspaces> ASSERT record::exists($value) REFERENCE ON DELETE CASCADE;
DEFINE FIELD OVERWRITE title_key ON TABLE knowledge_rich_document_title_anchors TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE last_rich_document_id ON TABLE knowledge_rich_document_title_anchors TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE claim_nonce ON TABLE knowledge_rich_document_title_anchors TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE created_at ON TABLE knowledge_rich_document_title_anchors TYPE datetime DEFAULT time::now();
DEFINE FIELD OVERWRITE updated_at ON TABLE knowledge_rich_document_title_anchors TYPE datetime DEFAULT time::now();
DEFINE INDEX OVERWRITE pk_knowledge_rich_document_title_anchors ON TABLE knowledge_rich_document_title_anchors FIELDS anchor_key UNIQUE;
DEFINE INDEX OVERWRITE uq_knowledge_rich_document_title_anchors_identity ON TABLE knowledge_rich_document_title_anchors FIELDS workspace_id, title_key UNIQUE;
CREATE ONLY knowledge_schema_registry:rich_document_title_anchors CONTENT {
    family_key: 'rich_document_title_anchors',
    table_name: 'knowledge_rich_document_title_anchors',
    record_family: 'Support',
    authority_class: 'support',
    schema_source: $schema_source,
    wp_id: 'WP-KERNEL-012',
    mt_id: 'MT-142'
};
UPDATE ONLY handshake_schema_state:primary SET
    revision = $schema_revision, target_revision = $schema_revision,
    generated_surql_sha256 = $generated_surql_sha256,
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,
    apply_state = 'schema_applied',
    updated_at = time::now();
COMMIT TRANSACTION;
"#.replace("UPDATE ONLY handshake_schema_state:primary SET", &format!("{}\nUPDATE ONLY handshake_schema_state:primary SET", post_mt109_upgrade_statements()))).as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_ACCOUNT_SETUP_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PREDECESSOR_GENERATED_SURREALQL_SHA256
                    .to_owned(),
                predecessor_info_fingerprint_sha256: PREDECESSOR_SCHEMA_INFO_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PREDECESSOR_UPGRADE_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PREDECESSOR_UPGRADE_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PREDECESSOR_UPGRADE_FINAL_STATE_MISMATCH: {state:?}"),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PREDECESSOR_UPGRADE_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}

/// MT-151 phase one for both allowlisted delta lineages: materialises `journal_key` on
/// existing journal rows in its own transaction, guarded by the exact predecessor state so it
/// never runs against any other lineage.
async fn materialise_mt151_journal_key(
    database: &SurrealAdminContext<'_>,
    predecessor_generated_surql_sha256: &str,
    predecessor_info_fingerprint_sha256: &str,
) -> Result<(), SurrealStorageError> {
    let materialise = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_MT151_MATERIALISE_STATE_CHANGED';\n\
}};\n\
{MT151_JOURNAL_KEY_MATERIALISE_STATEMENTS}\
COMMIT TRANSACTION;\n"
    );
    database
        .query_bound(
            materialise.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_ACCOUNT_SETUP_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: predecessor_generated_surql_sha256.to_owned(),
                predecessor_info_fingerprint_sha256: predecessor_info_fingerprint_sha256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;
    Ok(())
}

#[derive(SurrealValue)]
struct FolderSiblingKeyRow {
    id: RecordId,
    workspace_id: RecordId,
    parent_folder_id: Option<RecordId>,
    name: String,
    /// Selected only because the engine requires every ORDER BY idiom in the projection.
    #[allow(dead_code)]
    created_at: Datetime,
}

#[derive(SurrealValue)]
struct FolderSiblingKeyWrite {
    record: RecordId,
    sibling_key: String,
}

#[derive(SurrealValue)]
struct FolderSiblingKeyWrites {
    writes: Vec<FolderSiblingKeyWrite>,
}

fn record_id_key(record: &RecordId) -> String {
    match &record.key {
        RecordIdKey::String(value) => value.clone(),
        other => format!("{other:?}"),
    }
}

/// MT-152 phase one for every allowlisted predecessor lineage: defines `loom_folders.sibling_key`
/// in its own state-guarded transaction, then backfills every existing folder row. Rows are
/// visited in `(created_at, id)` order; the first holder of a key keeps it and each later
/// duplicate gets `<key>#dup<n>` (the visible `name` is never touched), with one structured
/// warning per collision naming every folder id, so the UNIQUE index built in phase two always
/// succeeds and the collision is visible rather than fatal. Idempotent: re-running after a crash
/// recomputes the same keys.
async fn materialise_mt152_folder_sibling_key(
    database: &SurrealAdminContext<'_>,
    predecessor_generated_surql_sha256: &str,
    predecessor_info_fingerprint_sha256: &str,
) -> Result<(), SurrealStorageError> {
    let define = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_MT152_FOLDER_SIBLING_KEY_STATE_CHANGED';\n\
}};\n\
{MT152_LOOM_FOLDER_SIBLING_KEY_FIELD_STATEMENTS}\
COMMIT TRANSACTION;\n"
    );
    database
        .query_bound(
            define.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_ACCOUNT_SETUP_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: predecessor_generated_surql_sha256.to_owned(),
                predecessor_info_fingerprint_sha256: predecessor_info_fingerprint_sha256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;
    backfill_mt152_folder_sibling_keys(database).await
}

async fn backfill_mt152_folder_sibling_keys(
    database: &SurrealAdminContext<'_>,
) -> Result<(), SurrealStorageError> {
    let mut response = database
        .query(
            "SELECT id, workspace_id, parent_folder_id, name, created_at FROM loom_folders \
             ORDER BY created_at ASC, id ASC;",
        )
        .await?;
    let rows: Vec<FolderSiblingKeyRow> = response.take(0)?;
    let mut holders: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut writes = Vec::with_capacity(rows.len());
    for row in rows {
        let workspace_id = record_id_key(&row.workspace_id);
        let parent_folder_id = row.parent_folder_id.as_ref().map(record_id_key);
        let base = super::loom_store::loom_folder_sibling_key(
            &workspace_id,
            parent_folder_id.as_deref(),
            &row.name,
        );
        let folder_id = record_id_key(&row.id);
        let seen = holders.entry(base.clone()).or_default();
        let sibling_key = if seen.is_empty() {
            base
        } else {
            format!("{base}#dup{}", seen.len())
        };
        seen.push(folder_id);
        writes.push(FolderSiblingKeyWrite {
            record: row.id,
            sibling_key,
        });
    }
    for (sibling_key, folder_ids) in holders.iter().filter(|(_, ids)| ids.len() > 1) {
        tracing::warn!(
            sibling_key = %sibling_key,
            folder_ids = ?folder_ids,
            kept = %folder_ids[0],
            "HANDSHAKE_SURREAL_LOOM_FOLDER_SIBLING_NAME_COLLISION: pre-existing folders share one sibling name; later duplicates keep their visible name and carry a '#dup<n>' sibling_key suffix (MT-152)"
        );
    }
    if writes.is_empty() {
        return Ok(());
    }
    database
        .query_bound(
            "BEGIN TRANSACTION; \
             FOR $write IN $writes { UPDATE $write.record SET sibling_key = $write.sibling_key RETURN NONE; }; \
             COMMIT TRANSACTION;",
            FolderSiblingKeyWrites { writes },
        )
        .await?;
    Ok(())
}

/// MT-142: upgrades an exact pre-MT-142 current store in place by adding only the
/// `knowledge_rich_document_title_anchors` table and its registry row inside one transaction
/// guarded by the exact prior state, then finalizes through the same fingerprint gate as every
/// other lineage. Application records are untouched. MT-151: the same transaction also applies
/// the MT-151 statements, because the finalize gate pins the current fingerprint.
async fn upgrade_pre_mt142_current(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_mt142_current(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_MT142_UPGRADE_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    materialise_mt151_journal_key(
        database,
        PRE_MT142_GENERATED_SURREALQL_SHA256,
        PRE_MT142_SCHEMA_INFO_SHA256,
    )
    .await?;
    materialise_mt152_folder_sibling_key(
        database,
        PRE_MT142_GENERATED_SURREALQL_SHA256,
        PRE_MT142_SCHEMA_INFO_SHA256,
    )
    .await?;
    let authority_delta = post_mt109_upgrade_statements();
    let upgrade = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_PRE_MT142_UPGRADE_STATE_CHANGED';\n\
}};\n\
{MT142_TITLE_ANCHOR_UPGRADE_STATEMENTS}\
{MT151_JOURNAL_KEY_AND_GRAPH_ANCHOR_UPGRADE_STATEMENTS}\
{MT152_FEMS_WRITE_ANCHOR_UPGRADE_STATEMENTS}\
{MT152_LOOM_FOLDER_SIBLING_KEY_INDEX_STATEMENTS}\
{authority_delta}\n\
UPDATE ONLY handshake_schema_state:primary SET\n\
    revision = $schema_revision, target_revision = $schema_revision,
    generated_surql_sha256 = $generated_surql_sha256,\n\
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,\n\
    apply_state = 'schema_applied',\n\
    updated_at = time::now();\n\
COMMIT TRANSACTION;\n"
    );
    let upgrade = complete_imported_schema_upgrade(upgrade);
    database
        .query_bound(
            upgrade.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_ACCOUNT_SETUP_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PRE_MT142_GENERATED_SURREALQL_SHA256.to_owned(),
                predecessor_info_fingerprint_sha256: PRE_MT142_SCHEMA_INFO_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT142_UPGRADE_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT142_UPGRADE_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT142_UPGRADE_FINAL_STATE_MISMATCH: {state:?}"),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT142_UPGRADE_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}

/// MT-151: upgrades an exact MT-142 current store in place by adding `loom_blocks.journal_key`
/// with its UNIQUE index (materialising the key on existing journal rows first) and the
/// `storage_graph_anchors` table inside one transaction guarded by the exact prior state, then
/// finalizes through the same fingerprint gate as every other lineage. Every other application
/// record is untouched.
async fn upgrade_pre_mt151_current(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_mt151_current(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_MT151_UPGRADE_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    materialise_mt151_journal_key(
        database,
        PRE_MT151_GENERATED_SURREALQL_SHA256,
        PRE_MT151_SCHEMA_INFO_SHA256,
    )
    .await?;
    materialise_mt152_folder_sibling_key(
        database,
        PRE_MT151_GENERATED_SURREALQL_SHA256,
        PRE_MT151_SCHEMA_INFO_SHA256,
    )
    .await?;
    let authority_delta = post_mt109_upgrade_statements();
    let upgrade = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_PRE_MT151_UPGRADE_STATE_CHANGED';\n\
}};\n\
{MT151_JOURNAL_KEY_AND_GRAPH_ANCHOR_UPGRADE_STATEMENTS}\
{MT152_FEMS_WRITE_ANCHOR_UPGRADE_STATEMENTS}\
{MT152_LOOM_FOLDER_SIBLING_KEY_INDEX_STATEMENTS}\
{authority_delta}\n\
UPDATE ONLY handshake_schema_state:primary SET\n\
    revision = $schema_revision, target_revision = $schema_revision,
    generated_surql_sha256 = $generated_surql_sha256,\n\
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,\n\
    apply_state = 'schema_applied',\n\
    updated_at = time::now();\n\
COMMIT TRANSACTION;\n"
    );
    let upgrade = complete_imported_schema_upgrade(upgrade);
    database
        .query_bound(
            upgrade.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_ACCOUNT_SETUP_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PRE_MT151_GENERATED_SURREALQL_SHA256.to_owned(),
                predecessor_info_fingerprint_sha256: PRE_MT151_SCHEMA_INFO_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT151_UPGRADE_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT151_UPGRADE_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT151_UPGRADE_FINAL_STATE_MISMATCH: {state:?}"),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT151_UPGRADE_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}

/// MT-152: upgrades an exact MT-151 current store in place by adding the
/// `fems_workspace_write_anchors` table inside one transaction guarded by the exact prior
/// state, then finalizes through the same fingerprint gate as every other lineage. Every
/// application record is untouched.
async fn upgrade_pre_mt152_current(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_mt152_current(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_MT152_UPGRADE_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    materialise_mt152_folder_sibling_key(
        database,
        PRE_MT152_GENERATED_SURREALQL_SHA256,
        PRE_MT152_SCHEMA_INFO_SHA256,
    )
    .await?;
    let authority_delta = post_mt109_upgrade_statements();
    let upgrade = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_PRE_MT152_UPGRADE_STATE_CHANGED';\n\
}};\n\
{MT152_FEMS_WRITE_ANCHOR_UPGRADE_STATEMENTS}\
{MT152_LOOM_FOLDER_SIBLING_KEY_INDEX_STATEMENTS}\
{authority_delta}\n\
UPDATE ONLY handshake_schema_state:primary SET\n\
    revision = $schema_revision, target_revision = $schema_revision,
    generated_surql_sha256 = $generated_surql_sha256,\n\
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,\n\
    apply_state = 'schema_applied',\n\
    updated_at = time::now();\n\
COMMIT TRANSACTION;\n"
    );
    let upgrade = complete_imported_schema_upgrade(upgrade);
    database
        .query_bound(
            upgrade.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_ACCOUNT_SETUP_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PRE_MT152_GENERATED_SURREALQL_SHA256.to_owned(),
                predecessor_info_fingerprint_sha256: PRE_MT152_SCHEMA_INFO_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT152_UPGRADE_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT152_UPGRADE_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT152_UPGRADE_FINAL_STATE_MISMATCH: {state:?}"),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT152_UPGRADE_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}

/// MT-150: upgrades an exact MT-109 current store in place by adding
/// `loom_edges.event_ledger_event_id` and `idx_loom_edges_event` inside one transaction guarded
/// by the exact prior state, then finalizes through the same fingerprint gate as every other
/// lineage. Every application row is untouched; pre-existing edges keep `NONE`.
async fn upgrade_pre_mt150_current(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_mt150_current(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_MT150_UPGRADE_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    let mt141_upgrade = mt141_upgrade_statements();
    let document_upgrade = mt120_document_upgrade_statements();
    let upgrade = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_PRE_MT150_UPGRADE_STATE_CHANGED';\n\
}};\n\
{MT150_LOOM_EDGE_RECEIPT_UPGRADE_STATEMENTS}\
{mt141_upgrade}{LOCAL_ACCOUNT_SETUP_STATEMENTS}\
{document_upgrade}\
UPDATE ONLY handshake_schema_state:primary SET\n\
    revision = $schema_revision, target_revision = $schema_revision,
    generated_surql_sha256 = $generated_surql_sha256,\n\
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,\n\
    apply_state = 'schema_applied',\n\
    updated_at = time::now();\n\
COMMIT TRANSACTION;\n"
    );
    let upgrade = complete_imported_schema_upgrade(upgrade);
    database
        .query_bound(
            upgrade.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_ACCOUNT_SETUP_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PRE_MT150_GENERATED_SURREALQL_SHA256.to_owned(),
                predecessor_info_fingerprint_sha256: PRE_MT150_SCHEMA_INFO_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT150_UPGRADE_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT150_UPGRADE_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT150_UPGRADE_FINAL_STATE_MISMATCH: {state:?}"),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT150_UPGRADE_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}

/// MT-141 R9: upgrades an exact MT-150 current store in place by re-defining
/// `atelier_media_source_provenance_ref.asset_id` with the composite provenance-ref constraint
/// inside one transaction guarded by the exact prior state, then finalizes through the same
/// fingerprint gate as every other lineage. Every application row is untouched.
async fn upgrade_pre_mt141_current(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_mt141_current(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_MT141_UPGRADE_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    let mt141_upgrade = mt141_upgrade_statements();
    let document_upgrade = mt120_document_upgrade_statements();
    let upgrade = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_PRE_MT141_UPGRADE_STATE_CHANGED';\n\
}};\n\
{mt141_upgrade}{LOCAL_ACCOUNT_SETUP_STATEMENTS}\
{document_upgrade}\
UPDATE ONLY handshake_schema_state:primary SET\n\
    revision = $schema_revision, target_revision = $schema_revision,
    generated_surql_sha256 = $generated_surql_sha256,\n\
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,\n\
    apply_state = 'schema_applied',\n\
    updated_at = time::now();\n\
COMMIT TRANSACTION;\n"
    );
    let upgrade = complete_imported_schema_upgrade(upgrade);
    database
        .query_bound(
            upgrade.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_ACCOUNT_SETUP_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PRE_MT141_GENERATED_SURREALQL_SHA256.to_owned(),
                predecessor_info_fingerprint_sha256: PRE_MT141_SCHEMA_INFO_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT141_UPGRADE_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT141_UPGRADE_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT141_UPGRADE_FINAL_STATE_MISMATCH: {state:?}"),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT141_UPGRADE_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}


#[derive(SurrealValue)]
struct RoutingSuccessorBindings {
    version: String, previous_revision: i64, revision: i64,
    namespace: String, database: String,
    previous_source: String, previous_generated: String, previous_info: String,
    source: String, generated: String, pending_info: String,
}

async fn upgrade_workspace_claim_predecessor(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
    predecessor: ObservedSchema,
    production: bool,
) -> Result<ObservedSchema, SurrealStorageError> {
    let (exact_predecessor, mismatch) = match previous_state.revision {
        revision175::REVISION => (
            revision175::recognizes(previous_state, production, &database.config)
                && revision175::matches_observed_catalog(&predecessor, production),
            "HANDSHAKE_SURREAL_REVISION_175_PREDECESSOR_MISMATCH",
        ),
        revision174::REVISION => (
            revision174::recognizes(previous_state, production, &database.config)
                && revision174::matches_observed_catalog(&predecessor, production),
            "HANDSHAKE_SURREAL_REVISION_174_PREDECESSOR_MISMATCH",
        ),
        revision173::REVISION => (
            revision173::recognizes(previous_state, production, &database.config)
                && revision173::matches_observed_catalog(&predecessor, production),
            "HANDSHAKE_SURREAL_REVISION_173_PREDECESSOR_MISMATCH",
        ),
        revision172::REVISION => (
            revision172::recognizes(previous_state, production, &database.config)
                && revision172::matches_observed_catalog(&predecessor, production),
            "HANDSHAKE_SURREAL_REVISION_172_PREDECESSOR_MISMATCH",
        ),
        revision171::REVISION => (
            revision171::recognizes(previous_state, production, &database.config)
                && revision171::matches_observed_catalog(&predecessor, production),
            "HANDSHAKE_SURREAL_REVISION_171_PREDECESSOR_MISMATCH",
        ),
        revision170::REVISION => (
            revision170::recognizes(previous_state, production, &database.config)
                && revision170::matches_observed_catalog(&predecessor, production),
            "HANDSHAKE_SURREAL_WORKSPACE_RECEIPT_PREDECESSOR_MISMATCH",
        ),
        revision169::REVISION => (
            revision169::recognizes(previous_state, production, &database.config)
                && revision169::matches_observed_catalog(&predecessor, production),
            "HANDSHAKE_SURREAL_CREDENTIAL_FIELD_PREDECESSOR_MISMATCH",
        ),
        revision168::REVISION => (
            revision168::recognizes(previous_state, production, &database.config)
                && revision168::matches_observed_catalog(&predecessor, production),
            "HANDSHAKE_SURREAL_WORKSPACE_CLAIM_PREDECESSOR_MISMATCH",
        ),
        _ => {
            let (_, production_fields, production_indexes) = PRE_MEMBER_PASSWORD_POLICY_PRODUCTION_INFO;
            (
                previous_state.is_exact_pre_member_password_policy(production, &database.config)
                    && predecessor.info_fingerprint_sha256 == previous_state.info_fingerprint_sha256
                    && (!production || (predecessor.fields_defined == production_fields
                        && predecessor.indexes_defined == production_indexes)),
                "HANDSHAKE_SURREAL_MEMBER_PASSWORD_POLICY_PREDECESSOR_MISMATCH",
            )
        }
    };
    if !exact_predecessor {
        return fail_closed(database, mismatch.to_owned()).await;
    }
    if ROUTING_SUCCESSOR_BASE_INFO.is_none()
        || (production && ROUTING_SUCCESSOR_PRODUCTION_INFO.is_none())
    {
        return fail_closed(database, "HANDSHAKE_SURREAL_MEMBER_PASSWORD_POLICY_INFO_UNMEASURED".to_owned()).await;
    }
    let resume_predecessor = previous_state.apply_state == "schema_applied"
        && matches!(previous_state.revision,
            revision170::REVISION
                | revision171::REVISION
                | revision172::REVISION
                | revision173::REVISION
                | revision174::REVISION
                | revision175::REVISION
        );
    if resume_predecessor && !production {
        ensure_knowledge_schema_registry(database).await?;
    }
    if read_knowledge_schema_registry_metadata(database).await?
        != expected_knowledge_schema_registry_metadata().map_err(SurrealStorageError::TransactionWorker)?
    {
        return fail_closed(database, "HANDSHAKE_SURREAL_MEMBER_PASSWORD_POLICY_REGISTRY_MISMATCH".to_owned()).await;
    }
    if production {
        verify_production_module_receipts(database).await?;
    }

    let previous_info = if resume_predecessor {
        finalize_schema_state_bound(database, FinalizeBindings {
            schema_version: SCHEMA_VERSION.to_owned(),
            schema_revision: previous_state.revision,
            namespace: database.config.namespace().to_owned(),
            database: database.config.database().to_owned(),
            source_manifest_sha256: previous_state.source_manifest_sha256.clone(),
            generated_surql_sha256: previous_state.generated_surql_sha256.clone(),
            pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
            info_fingerprint_sha256: predecessor.info_fingerprint_sha256.clone(),
        }).await?;
        predecessor.info_fingerprint_sha256
    } else {
        previous_state.info_fingerprint_sha256.clone()
    };
    let source = if production { production_source_sha256() } else { SCHEMA_LINEAGE_SHA256.to_owned() };
    let generated = if production { production_generated_sha256() } else { GENERATED_SURREALQL_SHA256.to_owned() };
    let mut schema_delta = match previous_state.revision {
        // The refresh of retained inputs below belongs to revision 172.
        revision175::REVISION | revision174::REVISION | revision173::REVISION => String::new(),
        revision172::REVISION => revision172::upgrade_statements(production),
        revision171::REVISION | revision170::REVISION | revision169::REVISION => String::new(),
        revision168::REVISION => revision168::append_upgrade_statements(String::new()),
        _ => revision168::append_upgrade_statements(
            schema_function_definition("wp012_member_redemption_password_read").to_owned(),
        ),
    };
    if !matches!(
        previous_state.revision,
        revision171::REVISION | revision172::REVISION | revision173::REVISION | revision174::REVISION | revision175::REVISION
    ) {
        if previous_state.revision != revision170::REVISION {
            schema_delta.push_str(&revision169::upgrade_statements());
        }
        for name in revision170::RECEIPT_FUNCTIONS {
            schema_delta.push_str(schema_function_definition(name));
            schema_delta.push('\n');
        }
    }
    if previous_state.revision < revision172::REVISION {
        let delta = revision171::upgrade_statements(production, &schema_delta);
        schema_delta.push_str(&delta);
    }
    if previous_state.revision <= revision173::REVISION {
        revision173::append_upgrade(&mut schema_delta);
    }
    // Older migrations already emit the canonical workspace-delete function.
    if matches!(previous_state.revision, revision173::REVISION | revision174::REVISION) {
        schema_delta.push_str(schema_function_definition("mt120_workspace_delete"));
        schema_delta.push('\n');
    }
    // Earlier revisions install the complete revision-172 shared block, including this function.
    if previous_state.revision >= revision172::REVISION {
        schema_delta.push_str(schema_function_definition("wp012_resource_grant_holder_read"));
        schema_delta.push('\n');
    }
    if production && previous_state.revision < revision172::REVISION {
        // This path never reaches the ModelLane bootstrap and its refresh, so the inputs of retained rows are
        // derived again here. This is a precaution: no known product path wrote such rows under revisions 164
        // to 171. An error in the statement rolls the whole upgrade back. A damaged row whose derivation raises
        // no error, such as a handoff without a hash, does not stop the upgrade.
        schema_delta.push_str(super::model_lane::REVISION_172_SOURCE_INPUT_REFRESH);
    }
    let upgrade = format!(r#"
BEGIN TRANSACTION;
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;
IF $current = NONE OR $current.version != $version
 OR $current.revision != $previous_revision OR $current.target_revision != $previous_revision
 OR $current.namespace != $namespace OR $current.database != $database
 OR $current.source_manifest_sha256 != $previous_source
 OR $current.generated_surql_sha256 != $previous_generated
 OR $current.info_fingerprint_sha256 != $previous_info OR $current.apply_state != 'complete'
{{ THROW 'HANDSHAKE_SURREAL_MEMBER_PASSWORD_POLICY_STATE_CHANGED'; }};
{schema_delta}
UPDATE ONLY handshake_schema_state:primary SET revision = $revision, target_revision = $revision,
 source_manifest_sha256 = $source, generated_surql_sha256 = $generated,
 info_fingerprint_sha256 = $pending_info, apply_state = 'schema_applied', updated_at = time::now();
COMMIT TRANSACTION;
"#);
    database.query_bound_with_transaction_throw(upgrade, RoutingSuccessorBindings {
        version: SCHEMA_VERSION.to_owned(),
        previous_revision: previous_state.revision,
        revision: SCHEMA_REVISION,
        namespace: database.config.namespace().to_owned(),
        database: database.config.database().to_owned(),
        previous_source: previous_state.source_manifest_sha256.clone(),
        previous_generated: previous_state.generated_surql_sha256.clone(),
        previous_info,
        source: source.clone(),
        generated: generated.clone(),
        pending_info: PENDING_SCHEMA_INFO_SHA256.to_owned(),
    }, production.then_some("An error occurred: HSK-SCHEMA-172-KNOWLEDGE-ENTITY-DUPLICATE")).await?;

    let observed = if production {
        inspect_production_schema(database).await?
    } else {
        let observed = inspect_schema(database).await?;
        verify_expected_info_fingerprint(database, &observed).await?;
        observed
    };
    finalize_schema_state_bound(database, FinalizeBindings {
        schema_version: SCHEMA_VERSION.to_owned(),
        schema_revision: SCHEMA_REVISION,
        namespace: database.config.namespace().to_owned(),
        database: database.config.database().to_owned(),
        source_manifest_sha256: source,
        generated_surql_sha256: generated.clone(),
        pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
        info_fingerprint_sha256: observed.info_fingerprint_sha256.clone(),
    }).await?;
    let complete = read_context_and_state(database).await?.ok_or_else(||
        SurrealStorageError::TransactionWorker("Member password policy successor complete receipt missing".to_owned()))?;
    let complete_identity = if production {
        has_production_identity(&complete, &database.config)
    } else {
        complete.is_exact_current(&database.config)
    };
    if !complete_identity || complete.generated_surql_sha256 != generated
        || complete.apply_state != "complete"
        || complete.info_fingerprint_sha256 != observed.info_fingerprint_sha256
    {
        return fail_closed(database, "HANDSHAKE_SURREAL_MEMBER_PASSWORD_POLICY_COMPLETE_MISMATCH".to_owned()).await;
    }
    Ok(observed)
}

async fn upgrade_pre_routing(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
    production: bool,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_routing(production, &database.config) {
        return fail_closed(database, "HANDSHAKE_SURREAL_PRE_ROUTING_PRECONDITION_FAILED".to_owned()).await;
    }
    let predecessor = read_schema_catalog(database).await?;
    let expected_catalog = if production { revision166::PRODUCTION_CATALOG } else { revision166::BASE_CATALOG };
    if revision166::predecessor_catalog_sha256(production)? != expected_catalog {
        return fail_closed(database, "HANDSHAKE_SURREAL_PRE_ROUTING_SOURCE_CATALOG_MISMATCH".to_owned()).await;
    }
    let old_production = EXPECTED_PRODUCTION_SCHEMA_PIN;
    if predecessor.info_fingerprint_sha256 != previous_state.info_fingerprint_sha256
        || (production && !old_production.is_some_and(|pin|
            predecessor.info_fingerprint_sha256 == pin.0 && predecessor.fields_defined == pin.1
                && predecessor.indexes_defined == pin.2)) {
        return fail_closed(database, format!(
            "HANDSHAKE_SURREAL_PRE_ROUTING_CATALOG_MISMATCH: observed={}; fields={}; indexes={}",
            predecessor.info_fingerprint_sha256, predecessor.fields_defined, predecessor.indexes_defined)).await;
    }
    if read_knowledge_schema_registry_metadata(database).await?
        != expected_knowledge_schema_registry_metadata().map_err(SurrealStorageError::TransactionWorker)? {
        return fail_closed(database, "HANDSHAKE_SURREAL_FIRST_PIN_REGISTRY_MISMATCH".to_owned()).await;
    }
    let model_lane_upgrade = if production {
        verify_other_production_module_receipts(database).await?;
        Some(super::model_lane::prepare_routing_model_lane_schema_upgrade(database).await?)
    } else { None };
    if ROUTING_SUCCESSOR_BASE_INFO.is_none()
        || (production && ROUTING_SUCCESSOR_PRODUCTION_INFO.is_none()) {
        return fail_closed(database, "HANDSHAKE_SURREAL_ROUTING_SUCCESSOR_INFO_UNMEASURED".to_owned()).await;
    }
    let source = if production { production_source_sha256() } else { SCHEMA_LINEAGE_SHA256.to_owned() };
    let generated = if production { production_generated_sha256() } else { GENERATED_SURREALQL_SHA256.to_owned() };
    let upgrade = format!(r#"
BEGIN TRANSACTION;
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;
IF $current = NONE OR $current.version != $version
 OR $current.revision != $previous_revision OR $current.target_revision != $previous_revision
 OR $current.namespace != $namespace OR $current.database != $database
 OR $current.source_manifest_sha256 != $previous_source
 OR $current.generated_surql_sha256 != $previous_generated
 OR $current.info_fingerprint_sha256 != $previous_info OR $current.apply_state != 'complete'
{{ THROW 'HANDSHAKE_SURREAL_PRE_ROUTING_STATE_CHANGED'; }};
{}
{}
{}
{}
UPDATE ONLY handshake_schema_state:primary SET revision = $revision, target_revision = $revision,
 source_manifest_sha256 = $source, generated_surql_sha256 = $generated,
 info_fingerprint_sha256 = $pending_info, apply_state = 'schema_applied', updated_at = time::now();
COMMIT TRANSACTION;
"#, revision166::upgrade_statements(production)
        + schema_function_definition("wp012_first_owner_workspace_source")
        + "\n" + &revision169::upgrade_statements(),
        model_lane_upgrade.as_ref().map(|prepared| prepared.routing_sql_fragment()).unwrap_or_default(),
        revision166::cloud_upgrade_statements(production),
        revision171::upgrade_statements_after(production, revision171::PriorUpgrade::ModelLane));
    let SurrealValueData::Object(mut bindings) = SurrealValue::into_value(RoutingSuccessorBindings {
        version: SCHEMA_VERSION.to_owned(), previous_revision: PRE_ROUTING_REVISION,
        revision: SCHEMA_REVISION, namespace: database.config.namespace().to_owned(), database: database.config.database().to_owned(),
        previous_source: previous_state.source_manifest_sha256.clone(),
        previous_generated: previous_state.generated_surql_sha256.clone(), previous_info: previous_state.info_fingerprint_sha256.clone(),
        source: source.clone(), generated: generated.clone(), pending_info: PENDING_SCHEMA_INFO_SHA256.to_owned(),
    }) else {
        return Err(SurrealStorageError::TransactionWorker("Routing successor bindings must be an object".to_owned()));
    };
    if let Some(prepared) = model_lane_upgrade { prepared.append_native_bindings(&mut bindings); }
    database.query_bound(upgrade, bindings).await?;
    let pending = read_context_and_state(database).await?
        .ok_or_else(|| SurrealStorageError::TransactionWorker("Routing successor pending receipt missing".to_owned()))?;
    let pending_identity = if production { has_production_identity(&pending, &database.config) } else { pending.has_stable_v1_identity(&database.config) };
    if !pending_identity || pending.generated_surql_sha256 != generated
        || pending.apply_state != "schema_applied" || pending.info_fingerprint_sha256 != PENDING_SCHEMA_INFO_SHA256 {
        return fail_closed(database, "HANDSHAKE_SURREAL_ROUTING_SUCCESSOR_PENDING_MISMATCH".to_owned()).await;
    }
    let observed = if production {
        verify_production_module_receipts(database).await?;
        inspect_production_schema(database).await?
    } else {
        ensure_knowledge_schema_registry(database).await?;
        let observed = inspect_schema(database).await?;
        verify_expected_info_fingerprint(database, &observed).await?;
        observed
    };
    finalize_schema_state_bound(database, FinalizeBindings {
        schema_version: SCHEMA_VERSION.to_owned(), schema_revision: SCHEMA_REVISION,
        namespace: database.config.namespace().to_owned(), database: database.config.database().to_owned(),
        source_manifest_sha256: source, generated_surql_sha256: generated.clone(),
        pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
        info_fingerprint_sha256: observed.info_fingerprint_sha256.clone(),
    }).await?;
    let complete = read_context_and_state(database).await?
        .ok_or_else(|| SurrealStorageError::TransactionWorker("Routing successor complete receipt missing".to_owned()))?;
    let complete_identity = if production { has_production_identity(&complete, &database.config) } else { complete.has_stable_v1_identity(&database.config) };
    if !complete_identity || complete.generated_surql_sha256 != generated
        || complete.apply_state != "complete" || complete.info_fingerprint_sha256 != observed.info_fingerprint_sha256 {
        return fail_closed(database, "HANDSHAKE_SURREAL_ROUTING_SUCCESSOR_COMPLETE_MISMATCH".to_owned()).await;
    }
    Ok(observed)
}

async fn upgrade_pre_member_enrollment(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
    production: bool,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_member_enrollment(production, &database.config) {
        return fail_closed(database, "HANDSHAKE_SURREAL_PRE_MEMBER_PRECONDITION_FAILED".to_owned()).await;
    }
    let predecessor = read_schema_catalog(database).await?;
    if predecessor.info_fingerprint_sha256 != previous_state.info_fingerprint_sha256
        || (production && (predecessor.fields_defined != PRE_MEMBER_PRODUCTION_FIELDS
            || predecessor.indexes_defined != PRE_MEMBER_PRODUCTION_INDEXES)) {
        return fail_closed(database, format!(
            "HANDSHAKE_SURREAL_PRE_MEMBER_CATALOG_MISMATCH: observed={}; fields={}; indexes={}",
            predecessor.info_fingerprint_sha256, predecessor.fields_defined, predecessor.indexes_defined)).await;
    }
    let model_lane_upgrade = if production {
        verify_other_production_module_receipts(database).await?;
        Some(super::model_lane::prepare_model_lane_schema_upgrade(database).await?)
    } else { None };
    if ROUTING_SUCCESSOR_BASE_INFO.is_none()
        || (production && ROUTING_SUCCESSOR_PRODUCTION_INFO.is_none()) {
        return fail_closed(database, "HANDSHAKE_SURREAL_MEMBER_SUCCESSOR_INFO_UNMEASURED".to_owned()).await;
    }
    let source = if production { production_source_sha256() } else { SCHEMA_LINEAGE_SHA256.to_owned() };
    let generated = if production { production_generated_sha256() } else { GENERATED_SURREALQL_SHA256.to_owned() };
    // DX-172-ROW8-BEFORE-AFTER-PERMS-01: pre-member stores do not replay the PRE_ARGUS shared
    // cohort, so re-emit the changed canonical live-session guard here.
    // DX-172-FN-ISOLATED-VARS-01: likewise re-emit the shared and model-registry declarations
    // whose function calls now pass the formerly ambient bindings explicitly.
    let schema_delta = revision168::append_upgrade_statements(format!(
        "{}\n{}{}\n{}", member_enrollment_upgrade_statements(), routing_receipt_upgrade_statements(),
        schema_function_definition("mt109_live_session"), revision171::pre_member_reemission(production),
    ));
    let upgrade = format!(r#"
BEGIN TRANSACTION;
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;
IF $current = NONE OR $current.version != $version
 OR $current.revision != $previous_revision OR $current.target_revision != $previous_revision
 OR $current.namespace != $namespace OR $current.database != $database
 OR $current.source_manifest_sha256 != $previous_source
 OR $current.generated_surql_sha256 != $previous_generated
 OR $current.info_fingerprint_sha256 != $previous_info OR $current.apply_state != 'complete'
{{ THROW 'HANDSHAKE_SURREAL_PRE_MEMBER_STATE_CHANGED'; }};
{}
{}
{}
{}
UPDATE ONLY handshake_schema_state:primary SET revision = $revision, target_revision = $revision,
 source_manifest_sha256 = $source, generated_surql_sha256 = $generated,
 info_fingerprint_sha256 = $pending_info, apply_state = 'schema_applied', updated_at = time::now();
COMMIT TRANSACTION;
"#, schema_delta,
        model_lane_upgrade.as_ref().map(|prepared| prepared.routing_sql_fragment()).unwrap_or_default(),
        revision166::cloud_upgrade_statements(production),
        revision171::upgrade_statements_after(
            production, revision171::PriorUpgrade::MemberEnrollmentAndModelLane,
        ));
    let SurrealValueData::Object(mut bindings) = SurrealValue::into_value(RoutingSuccessorBindings {
        version: SCHEMA_VERSION.to_owned(), previous_revision: PRE_MEMBER_ENROLLMENT_REVISION,
        revision: SCHEMA_REVISION, namespace: database.config.namespace().to_owned(), database: database.config.database().to_owned(),
        previous_source: previous_state.source_manifest_sha256.clone(),
        previous_generated: previous_state.generated_surql_sha256.clone(), previous_info: previous_state.info_fingerprint_sha256.clone(),
        source: source.clone(), generated: generated.clone(), pending_info: PENDING_SCHEMA_INFO_SHA256.to_owned(),
    }) else {
        return Err(SurrealStorageError::TransactionWorker("Member successor bindings must be an object".to_owned()));
    };
    if let Some(prepared) = model_lane_upgrade { prepared.append_native_bindings(&mut bindings); }
    database.query_bound(upgrade, bindings).await?;
    let pending = read_context_and_state(database).await?
        .ok_or_else(|| SurrealStorageError::TransactionWorker("Member successor pending receipt missing".to_owned()))?;
    let pending_identity = if production { has_production_identity(&pending, &database.config) } else { pending.has_stable_v1_identity(&database.config) };
    if !pending_identity || pending.generated_surql_sha256 != generated
        || pending.apply_state != "schema_applied" || pending.info_fingerprint_sha256 != PENDING_SCHEMA_INFO_SHA256 {
        return fail_closed(database, "HANDSHAKE_SURREAL_MEMBER_SUCCESSOR_PENDING_MISMATCH".to_owned()).await;
    }
    let observed = if production {
        verify_production_module_receipts(database).await?;
        inspect_production_schema(database).await?
    } else {
        ensure_knowledge_schema_registry(database).await?;
        let observed = inspect_schema(database).await?;
        verify_expected_info_fingerprint(database, &observed).await?;
        observed
    };
    finalize_schema_state_bound(database, FinalizeBindings {
        schema_version: SCHEMA_VERSION.to_owned(), schema_revision: SCHEMA_REVISION,
        namespace: database.config.namespace().to_owned(), database: database.config.database().to_owned(),
        source_manifest_sha256: source, generated_surql_sha256: generated.clone(),
        pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
        info_fingerprint_sha256: observed.info_fingerprint_sha256.clone(),
    }).await?;
    let complete = read_context_and_state(database).await?
        .ok_or_else(|| SurrealStorageError::TransactionWorker("Member successor complete receipt missing".to_owned()))?;
    let complete_identity = if production { has_production_identity(&complete, &database.config) } else { complete.has_stable_v1_identity(&database.config) };
    if !complete_identity || complete.generated_surql_sha256 != generated
        || complete.apply_state != "complete" || complete.info_fingerprint_sha256 != observed.info_fingerprint_sha256 {
        return fail_closed(database, "HANDSHAKE_SURREAL_MEMBER_SUCCESSOR_COMPLETE_MISMATCH".to_owned()).await;
    }
    Ok(observed)
}

async fn upgrade_pre_argus_receipt(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
    production: bool,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_argus_receipt(production, &database.config) {
        return fail_closed(database, "HANDSHAKE_SURREAL_PRE_ARGUS_PRECONDITION_FAILED".to_owned()).await;
    }
    let predecessor = read_schema_catalog(database).await?;
    if predecessor.info_fingerprint_sha256 != previous_state.info_fingerprint_sha256
        || (production && (predecessor.fields_defined != PRE_ARGUS_PRODUCTION_FIELDS
            || predecessor.indexes_defined != PRE_ARGUS_PRODUCTION_INDEXES)) {
        return fail_closed(database, format!(
            "HANDSHAKE_SURREAL_PRE_ARGUS_CATALOG_MISMATCH: observed={}; fields={}; indexes={}",
            predecessor.info_fingerprint_sha256, predecessor.fields_defined, predecessor.indexes_defined)).await;
    }
    let model_lane_upgrade = if production {
        super::cloud_model_lane::verify_schema_receipt(database).await?;
        super::palmistry::verify_schema_receipt(database).await?;
        super::swarm_outbox::verify_schema_receipt(database).await?;
        super::workspace_settings::verify_schema_receipt(database).await?;
        Some(super::model_lane::prepare_model_lane_schema_upgrade(database).await?)
    } else {
        None
    };
    if ROUTING_SUCCESSOR_BASE_INFO.is_none()
        || (production && ROUTING_SUCCESSOR_PRODUCTION_INFO.is_none()) {
        return fail_closed(database, "HANDSHAKE_SURREAL_ARGUS_SUCCESSOR_INFO_UNMEASURED".to_owned()).await;
    }
    let source = if production { production_source_sha256() } else { SCHEMA_LINEAGE_SHA256.to_owned() };
    let generated = if production { production_generated_sha256() } else { GENERATED_SURREALQL_SHA256.to_owned() };
    let upgrade = format!(r#"
BEGIN TRANSACTION;
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;
IF $current = NONE OR $current.version != $version
 OR $current.revision != $previous_revision OR $current.target_revision != $previous_revision
 OR $current.namespace != $namespace OR $current.database != $database
 OR $current.source_manifest_sha256 != $previous_source
 OR $current.generated_surql_sha256 != $previous_generated
 OR $current.info_fingerprint_sha256 != $previous_info OR $current.apply_state != 'complete'
{{ THROW 'HANDSHAKE_SURREAL_PRE_ARGUS_STATE_CHANGED'; }};
{}
{}
{}
{}
UPDATE ONLY handshake_schema_state:primary SET revision = $revision, target_revision = $revision,
 source_manifest_sha256 = $source, generated_surql_sha256 = $generated,
 info_fingerprint_sha256 = $pending_info, apply_state = 'schema_applied', updated_at = time::now();
COMMIT TRANSACTION;
"#, pre_argus_current_upgrade_statements(production),
        model_lane_upgrade.as_ref().map(|prepared| prepared.routing_sql_fragment()).unwrap_or_default(),
        revision166::cloud_upgrade_statements(production),
        revision171::upgrade_statements_after(
            production, revision171::PriorUpgrade::PreArgus,
        ));
    let SurrealValueData::Object(mut bindings) = SurrealValue::into_value(RoutingSuccessorBindings {
        version: SCHEMA_VERSION.to_owned(), previous_revision: PRE_ARGUS_RECEIPT_REVISION,
        revision: SCHEMA_REVISION, namespace: database.config.namespace().to_owned(), database: database.config.database().to_owned(),
        previous_source: previous_state.source_manifest_sha256.clone(),
        previous_generated: previous_state.generated_surql_sha256.clone(), previous_info: previous_state.info_fingerprint_sha256.clone(),
        source: source.clone(), generated: generated.clone(), pending_info: PENDING_SCHEMA_INFO_SHA256.to_owned(),
    }) else {
        return Err(SurrealStorageError::TransactionWorker("Argus successor bindings must be an object".to_owned()));
    };
    if let Some(prepared) = model_lane_upgrade {
        prepared.append_native_bindings(&mut bindings);
    }
    database.query_bound(upgrade, bindings).await?;
    let pending = read_context_and_state(database).await?
        .ok_or_else(|| SurrealStorageError::TransactionWorker("Argus successor pending receipt missing".to_owned()))?;
    let pending_identity = if production { has_production_identity(&pending, &database.config) } else { pending.has_stable_v1_identity(&database.config) };
    if !pending_identity || pending.generated_surql_sha256 != generated
        || pending.apply_state != "schema_applied" || pending.info_fingerprint_sha256 != PENDING_SCHEMA_INFO_SHA256 {
        return fail_closed(database, "HANDSHAKE_SURREAL_ARGUS_SUCCESSOR_PENDING_MISMATCH".to_owned()).await;
    }
    let observed = if production {
        verify_production_module_receipts(database).await?;
        inspect_production_schema(database).await?
    } else {
        ensure_knowledge_schema_registry(database).await?;
        let observed = inspect_schema(database).await?;
        verify_expected_info_fingerprint(database, &observed).await?;
        observed
    };
    finalize_schema_state_bound(database, FinalizeBindings {
        schema_version: SCHEMA_VERSION.to_owned(), schema_revision: SCHEMA_REVISION,
        namespace: database.config.namespace().to_owned(), database: database.config.database().to_owned(),
        source_manifest_sha256: source, generated_surql_sha256: generated.clone(),
        pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
        info_fingerprint_sha256: observed.info_fingerprint_sha256.clone(),
    }).await?;
    let complete = read_context_and_state(database).await?
        .ok_or_else(|| SurrealStorageError::TransactionWorker("Argus successor complete receipt missing".to_owned()))?;
    let complete_identity = if production { has_production_identity(&complete, &database.config) } else { complete.has_stable_v1_identity(&database.config) };
    if !complete_identity || complete.generated_surql_sha256 != generated
        || complete.apply_state != "complete" || complete.info_fingerprint_sha256 != observed.info_fingerprint_sha256 {
        return fail_closed(database, "HANDSHAKE_SURREAL_ARGUS_SUCCESSOR_COMPLETE_MISMATCH".to_owned()).await;
    }
    Ok(observed)
}

/// MT-168: upgrade only the workspace-delete lookup function from the exact revision-163 catalog.
async fn upgrade_pre_mt168_lookup_revision(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_mt168_lookup_revision(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_MT168_LOOKUP_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    let predecessor_observed = read_schema_catalog(database).await?;
    if predecessor_observed.info_fingerprint_sha256 != PRE_MT168_LOOKUP_INFO_SHA256 {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_PRE_MT168_LOOKUP_CATALOG_MISMATCH: expected={PRE_MT168_LOOKUP_INFO_SHA256}; observed={}",
                predecessor_observed.info_fingerprint_sha256
            ),
        )
        .await;
    }
    let schema_upgrade_start = SCHEMA
        .find("DEFINE FUNCTION OVERWRITE fn::mt120_workspace_delete(")
        .expect("canonical workspace-delete function");
    let schema_upgrade_end = schema_upgrade_start
        + SCHEMA[schema_upgrade_start..]
            .find("\nDEFINE FUNCTION OVERWRITE fn::mt120_document_delete(")
            .expect("following canonical document-delete function");
    let schema_upgrade = &SCHEMA[schema_upgrade_start..schema_upgrade_end];
    let upgrade = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_PRE_MT168_LOOKUP_STATE_CHANGED';\n\
}};\n\
{schema_upgrade}\n\
UPDATE ONLY handshake_schema_state:primary SET\n\
    revision = $schema_revision, target_revision = $schema_revision,\n\
    generated_surql_sha256 = $generated_surql_sha256,\n\
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,\n\
    apply_state = 'schema_applied',\n\
    updated_at = time::now();\n\
COMMIT TRANSACTION;\n"
    );
    let upgrade = complete_imported_schema_upgrade(upgrade);
    database
        .query_bound(
            upgrade.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_MT168_LOOKUP_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PRE_MT168_LOOKUP_GENERATED_SHA256.to_owned(),
                predecessor_info_fingerprint_sha256: PRE_MT168_LOOKUP_INFO_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT168_LOOKUP_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT168_LOOKUP_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT168_LOOKUP_FINAL_STATE_MISMATCH: {state:?}"),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT168_LOOKUP_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}

/// MT-170: upgrade the exact revision-162 predecessor in place to the current projection
/// identity constraints and standalone-note write guard.
async fn upgrade_pre_mt170_identity_revision(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_mt170_identity_revision(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_MT170_IDENTITY_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    let predecessor_observed = read_schema_catalog(database).await?;
    if predecessor_observed.info_fingerprint_sha256 != PRE_MT170_IDENTITY_INFO_SHA256 {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_PRE_MT170_IDENTITY_CATALOG_MISMATCH: expected={PRE_MT170_IDENTITY_INFO_SHA256}; observed={}",
                predecessor_observed.info_fingerprint_sha256
            ),
        )
        .await;
    }
    let schema_upgrade = indexed_grant_upgrade_statements();
    let upgrade = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_PRE_MT170_IDENTITY_STATE_CHANGED';\n\
}};\n\
{schema_upgrade}\n\
UPDATE ONLY handshake_schema_state:primary SET\n\
    revision = $schema_revision, target_revision = $schema_revision,\n\
    generated_surql_sha256 = $generated_surql_sha256,\n\
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,\n\
    apply_state = 'schema_applied',\n\
    updated_at = time::now();\n\
COMMIT TRANSACTION;\n"
    );
    let upgrade = complete_imported_schema_upgrade(upgrade);
    database
        .query_bound(
            upgrade.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_MT170_IDENTITY_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PRE_MT170_IDENTITY_GENERATED_SHA256.to_owned(),
                predecessor_info_fingerprint_sha256: PRE_MT170_IDENTITY_INFO_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT170_IDENTITY_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT170_IDENTITY_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT170_IDENTITY_FINAL_STATE_MISMATCH: {state:?}"),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_MT170_IDENTITY_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}

/// MT-164: upgrade the exact revision-161 catalog in place with only the five resolve-first
/// grant/access functions, so existing stores carry the same definitions as a fresh install.
async fn upgrade_pre_indexed_grant_current(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_indexed_grant_current(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_INDEXED_GRANT_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    let predecessor_observed = read_schema_catalog(database).await?;
    if predecessor_observed.info_fingerprint_sha256 != PRE_INDEXED_GRANT_INFO_SHA256 {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_PRE_INDEXED_GRANT_CATALOG_MISMATCH: expected={PRE_INDEXED_GRANT_INFO_SHA256}; observed={}",
                predecessor_observed.info_fingerprint_sha256
            ),
        )
        .await;
    }
    let grant_upgrade = indexed_grant_upgrade_statements();
    let upgrade = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_PRE_INDEXED_GRANT_STATE_CHANGED';\n\
}};\n\
{grant_upgrade}\n\
UPDATE ONLY handshake_schema_state:primary SET\n\
    revision = $schema_revision, target_revision = $schema_revision,\n\
    generated_surql_sha256 = $generated_surql_sha256,\n\
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,\n\
    apply_state = 'schema_applied',\n\
    updated_at = time::now();\n\
COMMIT TRANSACTION;\n"
    );
    let upgrade = complete_imported_schema_upgrade(upgrade);
    database
        .query_bound(
            upgrade.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_INDEXED_GRANT_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PRE_INDEXED_GRANT_GENERATED_SHA256.to_owned(),
                predecessor_info_fingerprint_sha256: PRE_INDEXED_GRANT_INFO_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_INDEXED_GRANT_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_INDEXED_GRANT_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_INDEXED_GRANT_FINAL_STATE_MISMATCH: {state:?}"),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_INDEXED_GRANT_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}

/// Upgrade the exact revision-160 catalog with the document-grant function and the MT-164 indexed
/// grant/access functions (revision 162 re-emits all five, the document grant among them).
async fn upgrade_pre_document_grant_current(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_document_grant_current(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_DOCUMENT_GRANT_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    let predecessor_observed = read_schema_catalog(database).await?;
    if predecessor_observed.info_fingerprint_sha256 != PRE_DOCUMENT_GRANT_INFO_SHA256 {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_PRE_DOCUMENT_GRANT_CATALOG_MISMATCH: expected={PRE_DOCUMENT_GRANT_INFO_SHA256}; observed={}",
                predecessor_observed.info_fingerprint_sha256
            ),
        )
        .await;
    }
    let document_upgrade = indexed_grant_upgrade_statements();
    let upgrade = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_PRE_DOCUMENT_GRANT_STATE_CHANGED';\n\
}};\n\
{document_upgrade}\n\
UPDATE ONLY handshake_schema_state:primary SET\n\
    revision = $schema_revision, target_revision = $schema_revision,\n\
    generated_surql_sha256 = $generated_surql_sha256,\n\
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,\n\
    apply_state = 'schema_applied',\n\
    updated_at = time::now();\n\
COMMIT TRANSACTION;\n"
    );
    let upgrade = complete_imported_schema_upgrade(upgrade);
    database
        .query_bound(
            upgrade.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_DOCUMENT_GRANT_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PRE_DOCUMENT_GRANT_GENERATED_SHA256.to_owned(),
                predecessor_info_fingerprint_sha256: PRE_DOCUMENT_GRANT_INFO_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_DOCUMENT_GRANT_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_DOCUMENT_GRANT_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_DOCUMENT_GRANT_FINAL_STATE_MISMATCH: {state:?}"),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_DOCUMENT_GRANT_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}

/// Revision 160 widens only standalone owned LoomBlock updates. The exact
/// revision-159 state is upgraded in place so existing stores receive the
/// same resource-grant predicate as fresh declarative installs.
async fn upgrade_pre_standalone_loom_update_current(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_standalone_loom_update_current(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_STANDALONE_LOOM_UPDATE_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    let predecessor_observed = read_schema_catalog(database).await?;
    if predecessor_observed.info_fingerprint_sha256 != PRE_STANDALONE_LOOM_UPDATE_INFO_SHA256 {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_PRE_STANDALONE_LOOM_UPDATE_CATALOG_MISMATCH: expected={PRE_STANDALONE_LOOM_UPDATE_INFO_SHA256}; observed={}",
                predecessor_observed.info_fingerprint_sha256
            ),
        )
        .await;
    }
    let loom_upgrade = standalone_loom_update_upgrade_statement();
    let delta_upgrade = schema_delta_upgrade_statements();
    let upgrade = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_PRE_STANDALONE_LOOM_UPDATE_STATE_CHANGED';\n\
}};\n\
{delta_upgrade}\n\
{loom_upgrade}\n\
UPDATE ONLY handshake_schema_state:primary SET\n\
    revision = $schema_revision, target_revision = $schema_revision,\n\
    generated_surql_sha256 = $generated_surql_sha256,\n\
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,\n\
    apply_state = 'schema_applied',\n\
    updated_at = time::now();\n\
COMMIT TRANSACTION;\n"
    );
    let upgrade = complete_imported_schema_upgrade(upgrade);
    database
        .query_bound(
            upgrade.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_STANDALONE_LOOM_UPDATE_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PRE_STANDALONE_LOOM_UPDATE_GENERATED_SHA256
                    .to_owned(),
                predecessor_info_fingerprint_sha256: PRE_STANDALONE_LOOM_UPDATE_INFO_SHA256
                    .to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_STANDALONE_LOOM_UPDATE_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_STANDALONE_LOOM_UPDATE_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!(
                    "HANDSHAKE_SURREAL_PRE_STANDALONE_LOOM_UPDATE_FINAL_STATE_MISMATCH: {state:?}"
                ),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_STANDALONE_LOOM_UPDATE_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}

/// Revision 159 changes only the EventLedger receipt permission function. The exact revision-158
/// state is upgraded in place so existing stores receive the same narrow creator-session rule as
/// a fresh declarative install.
async fn upgrade_pre_canvas_receipt_current(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_canvas_receipt_current(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_CANVAS_RECEIPT_UPGRADE_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    let predecessor_observed = read_schema_catalog(database).await?;
    if predecessor_observed.info_fingerprint_sha256 != PRE_CANVAS_RECEIPT_INFO_SHA256 {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_PRE_CANVAS_RECEIPT_CATALOG_MISMATCH: expected={PRE_CANVAS_RECEIPT_INFO_SHA256}; observed={}",
                predecessor_observed.info_fingerprint_sha256
            ),
        )
        .await;
    }
    let loom_update = standalone_loom_update_upgrade_statement();
    let receipt_upgrade = mt120_loom_receipt_upgrade_statement();
    let delta_upgrade = schema_delta_upgrade_statements();
    let upgrade = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_PRE_CANVAS_RECEIPT_UPGRADE_STATE_CHANGED';\n\
}};\n\
{delta_upgrade}\n\
{loom_update}\n\
{receipt_upgrade}\n\
UPDATE ONLY handshake_schema_state:primary SET\n\
    revision = $schema_revision, target_revision = $schema_revision,\n\
    generated_surql_sha256 = $generated_surql_sha256,\n\
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,\n\
    apply_state = 'schema_applied',\n\
    updated_at = time::now();\n\
COMMIT TRANSACTION;\n"
    );
    let upgrade = complete_imported_schema_upgrade(upgrade);
    database
        .query_bound(
            upgrade.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_CANVAS_RECEIPT_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PRE_CANVAS_RECEIPT_GENERATED_SHA256.to_owned(),
                predecessor_info_fingerprint_sha256: PRE_CANVAS_RECEIPT_INFO_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_CANVAS_RECEIPT_UPGRADE_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_CANVAS_RECEIPT_UPGRADE_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!(
                    "HANDSHAKE_SURREAL_PRE_CANVAS_RECEIPT_UPGRADE_FINAL_STATE_MISMATCH: {state:?}"
                ),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_CANVAS_RECEIPT_UPGRADE_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}

async fn upgrade_pre_account_setup(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_account_setup(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_ACCOUNT_SETUP_UPGRADE_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    let mt141_upgrade = LOCAL_ACCOUNT_SETUP_STATEMENTS;
    let document_upgrade = mt120_document_upgrade_statements();
    let upgrade = format!(
        "BEGIN TRANSACTION;\n\
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;\n\
IF $current = NONE\n\
    OR $current.version != $schema_version\n\
    OR $current.revision != $predecessor_revision\n\
    OR $current.target_revision != $predecessor_revision\n\
    OR $current.namespace != $namespace\n\
    OR $current.database != $database\n\
    OR $current.source_manifest_sha256 != $source_manifest_sha256\n\
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256\n\
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256\n\
    OR $current.apply_state != 'complete'\n\
{{\n\
    THROW 'HANDSHAKE_SURREAL_PRE_ACCOUNT_SETUP_UPGRADE_STATE_CHANGED';\n\
}};\n\
{mt141_upgrade}\
{document_upgrade}\
UPDATE ONLY handshake_schema_state:primary SET\n\
    revision = $schema_revision, target_revision = $schema_revision,
    generated_surql_sha256 = $generated_surql_sha256,\n\
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,\n\
    apply_state = 'schema_applied',\n\
    updated_at = time::now();\n\
COMMIT TRANSACTION;\n"
    );
    let upgrade = complete_imported_schema_upgrade(upgrade);
    database
        .query_bound(
            upgrade.as_str(),
            PredecessorUpgradeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                predecessor_revision: PRE_ACCOUNT_SETUP_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                predecessor_generated_surql_sha256: PRE_ACCOUNT_SETUP_GENERATED_SHA256.to_owned(),
                predecessor_info_fingerprint_sha256: PRE_ACCOUNT_SETUP_INFO_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                schema_source: "storage/surreal/schema.surql".to_owned(),
            },
        )
        .await?;

    let upgraded = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        Some(state) => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_ACCOUNT_SETUP_UPGRADE_STATE_MISMATCH: {state:?}"),
            )
            .await;
        }
        None => {
            return fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_ACCOUNT_SETUP_UPGRADE_STATE_MISSING".to_owned(),
            )
            .await;
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &upgraded, &observed.info_fingerprint_sha256).await?;
    match read_context_and_state(database).await? {
        Some(state) if state.is_exact_current(&database.config) => Ok(observed),
        Some(state) => {
            fail_closed(
                database,
                format!(
                    "HANDSHAKE_SURREAL_PRE_ACCOUNT_SETUP_UPGRADE_FINAL_STATE_MISMATCH: {state:?}"
                ),
            )
            .await
        }
        None => {
            fail_closed(
                database,
                "HANDSHAKE_SURREAL_PRE_ACCOUNT_SETUP_UPGRADE_FINAL_STATE_MISSING".to_owned(),
            )
            .await
        }
    }
}

fn mt109_authority_upgrade_bindings(config: &SurrealStorageConfig) -> PredecessorUpgradeBindings {
    PredecessorUpgradeBindings {
        schema_version: SCHEMA_VERSION.to_owned(),
        schema_revision: SCHEMA_REVISION,
        predecessor_revision: PRE_ACCOUNT_SETUP_REVISION,
        namespace: config.namespace().to_owned(),
        database: config.database().to_owned(),
        source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
        predecessor_generated_surql_sha256: PRE_MT109_GENERATED_SURREALQL_SHA256.to_owned(),
        predecessor_info_fingerprint_sha256: PRE_MT109_SCHEMA_INFO_SHA256.to_owned(),
        generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
        pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
        schema_source: "storage/surreal/schema.surql".to_owned(),
    }
}

fn mt109_authority_upgrade_query() -> String {
    let authority_delta = post_mt109_upgrade_statements();
    complete_imported_schema_upgrade(format!(
        r#"
BEGIN TRANSACTION;
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;
IF $current = NONE
    OR $current.version != $schema_version
    OR $current.revision != $predecessor_revision
    OR $current.target_revision != $predecessor_revision
    OR $current.namespace != $namespace
    OR $current.database != $database
    OR $current.source_manifest_sha256 != $source_manifest_sha256
    OR $current.generated_surql_sha256 != $predecessor_generated_surql_sha256
    OR $current.info_fingerprint_sha256 != $predecessor_info_fingerprint_sha256
    OR $current.apply_state != 'complete'
{{
    THROW 'HANDSHAKE_SURREAL_PRE_MT109_UPGRADE_STATE_CHANGED';
}};
{authority_delta}
UPDATE ONLY handshake_schema_state:primary SET
    revision = $schema_revision, target_revision = $schema_revision,
    generated_surql_sha256 = $generated_surql_sha256,
    info_fingerprint_sha256 = $pending_info_fingerprint_sha256,
    apply_state = 'schema_applied',
    updated_at = time::now();
COMMIT TRANSACTION;
"#
    ))
}

async fn upgrade_pre_mt109_current(
    database: &SurrealAdminContext<'_>,
    previous_state: &SchemaState,
) -> Result<ObservedSchema, SurrealStorageError> {
    if !previous_state.is_exact_pre_mt109_current(&database.config) {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_PRE_MT109_UPGRADE_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    // The old receipt predates its out-of-band authority overlay. Accept only either complete
    // observed catalog, including every access/function/permission; the receipt alone is insufficient.
    let predecessor = read_schema_catalog(database).await?;
    if ![
        PRE_MT109_SCHEMA_INFO_SHA256,
        PRE_MT109_AUTHORITY_INFO_SHA256,
    ]
    .contains(&predecessor.info_fingerprint_sha256.as_str())
    {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_PRE_MT109_CATALOG_MISMATCH: observed={}",
                predecessor.info_fingerprint_sha256
            ),
        )
        .await;
    }
    database
        .query_bound(
            mt109_authority_upgrade_query().as_str(),
            mt109_authority_upgrade_bindings(&database.config),
        )
        .await?;
    let applied = match read_context_and_state(database).await? {
        Some(state) if state.is_schema_applied_current(&database.config) => state,
        other => {
            return fail_closed(
                database,
                format!("HANDSHAKE_SURREAL_PRE_MT109_APPLY_STATE_MISMATCH: {other:?}"),
            )
            .await
        }
    };
    ensure_knowledge_schema_registry(database).await?;
    let observed = inspect_schema(database).await?;
    verify_expected_info_fingerprint(database, &observed).await?;
    finalize_schema_state(database, &applied, &observed.info_fingerprint_sha256).await?;
    Ok(observed)
}

async fn finalize_schema_state(
    database: &SurrealAdminContext<'_>,
    applied_state: &SchemaState,
    info_fingerprint_sha256: &str,
) -> Result<(), SurrealStorageError> {
    if !applied_state.is_schema_applied_current(&database.config) || info_fingerprint_sha256.len() != 64 {
        return fail_closed(
            database,
            "HANDSHAKE_SURREAL_SCHEMA_FINALIZE_PRECONDITION_FAILED".to_owned(),
        )
        .await;
    }
    finalize_schema_state_bound(database, FinalizeBindings {
                schema_version: SCHEMA_VERSION.to_owned(),
                schema_revision: SCHEMA_REVISION,
                namespace: database.config.namespace().to_owned(),
                database: database.config.database().to_owned(),
                source_manifest_sha256: SCHEMA_LINEAGE_SHA256.to_owned(),
                generated_surql_sha256: GENERATED_SURREALQL_SHA256.to_owned(),
                pending_info_fingerprint_sha256: PENDING_SCHEMA_INFO_SHA256.to_owned(),
                info_fingerprint_sha256: info_fingerprint_sha256.to_owned(),
            }).await
}

async fn finalize_schema_state_bound(database: &SurrealAdminContext<'_>, bindings: FinalizeBindings) -> Result<(), SurrealStorageError> {
    database
        .query_bound(
            r#"
BEGIN TRANSACTION;
LET $current = SELECT * FROM ONLY handshake_schema_state:primary;
IF $current = NONE
    OR $current.version != $schema_version
    OR $current.revision != $schema_revision
    OR $current.target_revision != $schema_revision
    OR $current.namespace != $namespace
    OR $current.database != $database
    OR $current.source_manifest_sha256 != $source_manifest_sha256
    OR $current.generated_surql_sha256 != $generated_surql_sha256
    OR $current.info_fingerprint_sha256 != $pending_info_fingerprint_sha256
    OR $current.apply_state != 'schema_applied'
{
    THROW 'HANDSHAKE_SURREAL_SCHEMA_FINALIZE_STATE_CHANGED';
};
UPDATE ONLY handshake_schema_state:primary SET
    info_fingerprint_sha256 = $info_fingerprint_sha256,
    apply_state = 'complete',
    updated_at = time::now();
COMMIT TRANSACTION;
"#,
            bindings,
        )
        .await?;
    Ok(())
}

async fn observe_schema(
    database: &SurrealAdminContext<'_>,
    state: SchemaState,
    outcome: SchemaBootstrapOutcome,
) -> Result<SchemaBootstrapReport, SurrealStorageError> {
    let observed = inspect_schema(database).await?;
    report_from_observed(database, state, observed, outcome).await
}

async fn report_from_observed(
    database: &SurrealAdminContext<'_>,
    state: SchemaState,
    observed: ObservedSchema,
    outcome: SchemaBootstrapOutcome,
) -> Result<SchemaBootstrapReport, SurrealStorageError> {
    verify_expected_info_fingerprint(database, &observed).await?;
    if observed.info_fingerprint_sha256 != state.info_fingerprint_sha256 {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_SCHEMA_INFO_FINGERPRINT_MISMATCH: expected={}; observed={}",
                state.info_fingerprint_sha256, observed.info_fingerprint_sha256
            ),
        )
        .await;
    }

    Ok(build_schema_report(state, observed, outcome, 1))
}

fn build_schema_report(state: SchemaState, observed: ObservedSchema, outcome: SchemaBootstrapOutcome, declarative_schema_files: usize) -> SchemaBootstrapReport {
    SchemaBootstrapReport {
        schema_version: state.version,
        namespace: state.namespace,
        database: state.database,
        declarative_schema_files,
        source_manifest_sha256: state.source_manifest_sha256,
        generated_surql_sha256: state.generated_surql_sha256,
        info_fingerprint_sha256: state.info_fingerprint_sha256,
        tables_defined: observed.tables_defined,
        fields_defined: observed.fields_defined,
        indexes_defined: observed.indexes_defined,
        table_names: observed.table_names,
        outcome,
        reused_existing_schema: outcome.reused_existing_schema(),
    }
}

async fn verify_expected_info_fingerprint(
    database: &SurrealAdminContext<'_>,
    observed: &ObservedSchema,
) -> Result<(), SurrealStorageError> {
    let Some(expected_info) = ROUTING_SUCCESSOR_BASE_INFO else {
        return fail_closed(database, "HANDSHAKE_SURREAL_ROUTING_SUCCESSOR_BASE_INFO_UNMEASURED".to_owned()).await;
    };
    if expected_info.bytes().all(|byte| byte == b'0') {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_SCHEMA_INFO_FINGERPRINT_UNPINNED: observed={}",
                observed.info_fingerprint_sha256
            ),
        )
        .await;
    }
    if observed.info_fingerprint_sha256 != expected_info {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_SCHEMA_INFO_FINGERPRINT_MISMATCH: expected={expected_info}; observed={}",
                observed.info_fingerprint_sha256
            ),
        )
        .await;
    }
    Ok(())
}

async fn inspect_schema(
    database: &SurrealAdminContext<'_>,
) -> Result<ObservedSchema, SurrealStorageError> {
    let observed = read_schema_catalog(database).await?;
    let mut expected_names = TABLE_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    expected_names.sort();
    if observed.table_names != expected_names {
        return fail_closed(database, format!("HANDSHAKE_SURREAL_SCHEMA_TABLE_SET_MISMATCH: expected={expected_names:?}; observed={:?}", observed.table_names)).await;
    }
    if observed.fields_defined != FIELD_DEFINITION_COUNT
        || observed.indexes_defined != INDEX_DEFINITION_COUNT
    {
        return fail_closed(
            database,
            format!(
                "HANDSHAKE_SURREAL_SCHEMA_INFO_MISMATCH: tables={}; fields={}; indexes={}",
                observed.tables_defined, observed.fields_defined, observed.indexes_defined
            ),
        )
        .await;
    }
    Ok(observed)
}

async fn read_schema_catalog(
    database: &SurrealAdminContext<'_>,
) -> Result<ObservedSchema, SurrealStorageError> {
    let mut db_info_response = database.query("INFO FOR DB STRUCTURE;").await?;
    let db_info: SurrealValueData = db_info_response.take(0)?;
    for category in DATABASE_STRUCTURE_CATEGORIES {
        if let Err(reason) = array_len(&db_info, category) {
            return fail_closed(database, reason).await;
        }
    }
    let mut table_names = match parse_named_array(&db_info, "tables") {
        Ok(names) => names,
        Err(reason) => return fail_closed(database, reason).await,
    };
    table_names.sort();

    if table_names.is_empty() {
        return Ok(ObservedSchema {
            info_fingerprint_sha256: canonical_catalog_fingerprint(db_info, BTreeMap::new()),
            tables_defined: 0, fields_defined: 0, indexes_defined: 0, table_names,
        });
    }
    let mut fields_defined = 0usize;
    let mut indexes_defined = 0usize;
    let mut table_info_by_name = BTreeMap::new();
    let table_info_query = table_names
        .iter()
        .map(|table| format!("INFO FOR TABLE `{table}` STRUCTURE;"))
        .collect::<String>();
    let mut table_responses = database.query(table_info_query).await?;
    for (statement_index, table) in table_names.iter().enumerate() {
        let table_info: SurrealValueData = table_responses.take(statement_index)?;
        for category in ["events", "fields", "indexes", "lives", "tables"] {
            if let Err(reason) = array_len(&table_info, category) {
                return fail_closed(database, reason).await;
            }
        }
        fields_defined += match array_len(&table_info, "fields") {
            Ok(count) => count,
            Err(reason) => return fail_closed(database, reason).await,
        };
        indexes_defined += match array_len(&table_info, "indexes") {
            Ok(count) => count,
            Err(reason) => return fail_closed(database, reason).await,
        };
        table_info_by_name.insert(table.clone(), table_info);
    }

    Ok(ObservedSchema {
        info_fingerprint_sha256: canonical_catalog_fingerprint(db_info, table_info_by_name),
        tables_defined: table_names.len(),
        fields_defined,
        indexes_defined,
        table_names,
    })
}

pub(super) fn info_entry_name(value: &SurrealValueData) -> Option<&str> {
    let SurrealValueData::Object(object) = value else {
        return None;
    };
    let Some(SurrealValueData::String(name)) = object.get("name") else {
        return None;
    };
    Some(name)
}

/// The ONE definition of the live schema fingerprint: `INFO FOR DB STRUCTURE` plus every
/// table's `INFO FOR TABLE ... STRUCTURE`, canonicalised (named catalog entries sorted, index
/// column order kept) with the engine's table catalog ids stripped, serialised and hashed.
/// Bootstrap (`inspect_schema`) and the test inspector both pin
/// [`EXPECTED_SCHEMA_INFO_SHA256`] through this function, so they cannot disagree.
///
/// MT-151: table catalog ids (`tables[].id` in STRUCTURE output) are the engine's allocation
/// counter, not schema. A fresh apply numbers each table by its script position; a store
/// upgraded in place by a delta `DEFINE TABLE` allocates the next free id and every later
/// table keeps its old number, so a fingerprint that kept ids could never be reached by any
/// table-adding lineage (run mt142-LIB-20260911T124424Z: every drifting entry was
/// `tables[].id`, 233 fresh vs 300 upgraded for the added table). The MT-138 Atelier catalog
/// fingerprint already strips them for the same reason (`strip_table_catalog_id`).
pub(super) fn canonical_catalog_fingerprint(
    db_info: SurrealValueData,
    tables: BTreeMap<String, SurrealValueData>,
) -> String {
    let canonical = CanonicalInfoEnvelope {
        database: strip_nested_table_catalog_ids(db_info),
        tables: tables
            .into_iter()
            .map(|(name, info)| (name, strip_nested_table_catalog_ids(info)))
            .collect(),
    };
    let canonical_json =
        serde_json::to_string(&canonical).expect("canonical structured INFO serializes losslessly");
    sha256_hex(canonical_json.as_bytes())
}

pub(super) fn canonicalize_info(value: SurrealValueData) -> SurrealValueData {
    match value {
        SurrealValueData::Object(object) => {
            let mut canonical = SurrealObject::new();
            for (key, value) in object.into_inner() {
                canonical.insert(key, canonicalize_info(value));
            }
            SurrealValueData::Object(canonical)
        }
        SurrealValueData::Array(array) => {
            let mut canonical = array
                .into_vec()
                .into_iter()
                .map(canonicalize_info)
                .collect::<Vec<_>>();
            if canonical
                .iter()
                .all(|entry| info_entry_name(entry).is_some())
            {
                canonical.sort_by(|left, right| info_entry_name(left).cmp(&info_entry_name(right)));
            }
            SurrealValueData::Array(SurrealArray::from(canonical))
        }
        scalar => scalar,
    }
}

fn parse_table_definitions(
    value: &SurrealValueData,
) -> Result<BTreeMap<String, AtelierTableDefinition>, String> {
    let SurrealValueData::Object(object) = value else {
        return Err("HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: expected object".to_owned());
    };
    let Some(SurrealValueData::Array(tables)) = object.get("tables") else {
        return Err("HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: missing `tables` array".to_owned());
    };

    let mut definitions = BTreeMap::new();
    for entry in tables.iter() {
        let SurrealValueData::Object(table) = entry else {
            return Err(
                "HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: `tables` entry is not an object".to_owned(),
            );
        };
        let name = info_entry_name(entry)
            .map(|name| name.trim_matches('`').to_owned())
            .ok_or_else(|| {
                "HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: `tables` entry missing name".to_owned()
            })?;
        let Some(SurrealValueData::Bool(schemafull)) = table.get("schemafull") else {
            return Err(format!(
                "HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: table `{name}` missing schemafull"
            ));
        };
        let Some(SurrealValueData::Object(kind)) = table.get("kind") else {
            return Err(format!(
                "HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: table `{name}` missing kind object"
            ));
        };
        let Some(SurrealValueData::String(kind)) = kind.get("kind") else {
            return Err(format!(
                "HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: table `{name}` missing kind token"
            ));
        };
        let is_view = table
            .get("view")
            .is_some_and(|view| !matches!(view, SurrealValueData::None | SurrealValueData::Null));
        let definition = AtelierTableDefinition {
            schemafull: *schemafull,
            kind: kind.to_owned(),
            is_view,
        };
        if definitions.insert(name.clone(), definition).is_some() {
            return Err(format!(
                "HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: duplicate table `{name}`"
            ));
        }
    }
    Ok(definitions)
}

fn parse_named_structures(
    value: &SurrealValueData,
    key: &str,
) -> Result<BTreeMap<String, SurrealValueData>, String> {
    let SurrealValueData::Object(object) = value else {
        return Err("HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: expected object".to_owned());
    };
    let Some(SurrealValueData::Array(array)) = object.get(key) else {
        return Err(format!(
            "HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: missing `{key}` array"
        ));
    };
    let mut definitions = BTreeMap::new();
    for entry in array.iter() {
        let name = info_entry_name(entry)
            .map(|name| name.trim_matches('`').to_owned())
            .ok_or_else(|| {
                format!("HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: `{key}` entry missing name")
            })?;
        if definitions.insert(name.clone(), entry.clone()).is_some() {
            return Err(format!(
                "HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: duplicate `{key}` entry `{name}`"
            ));
        }
    }
    Ok(definitions)
}

fn strip_table_catalog_id(value: SurrealValueData) -> SurrealValueData {
    match value {
        SurrealValueData::Object(object) => {
            let mut object = object.into_inner();
            object.remove("id");
            SurrealValueData::Object(SurrealObject::from(object))
        }
        value => value,
    }
}

fn strip_nested_table_catalog_ids(value: SurrealValueData) -> SurrealValueData {
    match value {
        SurrealValueData::Object(object) => {
            let mut normalized = SurrealObject::new();
            for (key, value) in object.into_inner() {
                let value = if key == "tables" {
                    match value {
                        SurrealValueData::Array(array) => {
                            SurrealValueData::Array(SurrealArray::from(
                                array
                                    .into_vec()
                                    .into_iter()
                                    .map(strip_table_catalog_id)
                                    .collect::<Vec<_>>(),
                            ))
                        }
                        value => value,
                    }
                } else {
                    value
                };
                normalized.insert(key, canonicalize_info(value));
            }
            SurrealValueData::Object(normalized)
        }
        value => canonicalize_info(value),
    }
}

pub(super) fn parse_named_array(
    value: &SurrealValueData,
    key: &str,
) -> Result<Vec<String>, String> {
    let SurrealValueData::Object(object) = value else {
        return Err("HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: expected object".to_owned());
    };
    let Some(SurrealValueData::Array(array)) = object.get(key) else {
        return Err(format!(
            "HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: missing `{key}` array"
        ));
    };
    array
        .iter()
        .map(|entry| {
            info_entry_name(entry)
                .map(|name| name.trim_matches('`').to_owned())
                .ok_or_else(|| {
                    format!("HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: `{key}` entry missing name")
                })
        })
        .collect()
}

fn array_len(value: &SurrealValueData, key: &str) -> Result<usize, String> {
    let SurrealValueData::Object(object) = value else {
        return Err("HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: expected object".to_owned());
    };
    let Some(SurrealValueData::Array(array)) = object.get(key) else {
        return Err(format!(
            "HANDSHAKE_SURREAL_SCHEMA_INFO_INVALID: missing `{key}` array"
        ));
    };
    Ok(array.len())
}

async fn fail_closed<T>(
    database: &SurrealAdminContext<'_>,
    reason: String,
) -> Result<T, SurrealStorageError> {
    database
        .query_bound("THROW $reason;", ("reason", reason))
        .await?;
    unreachable!("THROW must fail closed")
}
