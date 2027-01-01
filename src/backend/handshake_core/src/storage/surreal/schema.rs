use std::collections::{BTreeMap, BTreeSet};

use futures::{stream, StreamExt, TryStreamExt};
use handshake_storage_support::compiled_schema_catalog_entries::declarative_function_name;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};
use surrealdb::types::{
    Array as SurrealArray, Object as SurrealObject, RecordId, SurrealValue,
    Value as SurrealValueData,
};
use tokio::sync::Mutex;

use super::{
    SurrealAdminContext, SurrealStorage, SurrealStorageConfig, SurrealStorageError, DEFAULT_DATABASE, DEFAULT_NAMESPACE,
};

pub const SCHEMA_VERSION: &str = "wp-kernel-012-surreal-v1";
pub const SCHEMA_REVISION: i64 = 178;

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
// Revision 177 (MT-230), MEASURED by the engine on two fresh stores with equal results; previous 1bb359cfb0a83cb3e9ea823ecac80484fb72fd896644a1e3c40af017113f02dc.
const ROUTING_SUCCESSOR_PRODUCTION_INFO: Option<(&str, usize, usize)> = Some((
    "d93a6e89940b595a06d16713ba56c41e54fdce1cb9a8f57bce8cc5ec4259c29c",
    3632,
    710,
));
// MT-172 R52 re-pin, PROJECTED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 650260ea958d4a4f6758f1776636b48bf50c442d41923256486e44fbee7d7c7b.
// MT-172 R52 re-pin, PROJECTED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 60c6f110bbbf74dc284611fa92be80cd6fbcd6d78d36b8c6256737d3732d7dab.
// MT-172 R52 re-pin (body of fn::mt109_session_row_live), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 68932805ba806629c7204bb05e6cc93e47f72e0289fd0ed5d9ac9c4e1e3bdca5.
// MT-172 lanes-10 a delegated login judges its own lineage with the rights of the rule, CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 473aee6870e67288c96066e48b811cbed0fc9dbf34f05e27cffa742c7ab49c20.
// Altered checkpoints and repeated designations (MT-172 lanes-17), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous b97481e13e66a9257bff2ecada642911e4645b1352dda7c1382689c560764752.
// Revision 173 measured by the MT-153 R08 engine capture. Revision 172 retains its own pins.
// Revision 177 (MT-230), MEASURED by the engine on two fresh stores with equal results; previous 39c17668b58bc9728a8e7acaa5aeaae0876b348517e903d20c571b1a3782daff.
const ROUTING_SUCCESSOR_BASE_INFO: Option<&str> =
    Some("1799bd7a787d1b68feb1913184412adc02a4e1769658c21e89906c4817578054");
// Revision 174. Reconstruct the prior predicates before applying the older Loom deltas.

// Apply the imported closure last, within the original guarded transaction.
// Retire the old global collection key outside the DEFINE-only delta emitter.
// Select final canonical Member and shared Source027 declarations after legacy upgrades.
// Catalog revision selection and independently measured INFO pins remain caller-owned.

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
// MT-142 re-pin: the synthesized predecessor store (at that time derived from the current schema.surql
// with the retired registry field) now carries knowledge_rich_document_title_anchors.
// MT-151 re-pin: it now also carries journal_key and storage_graph_anchors, with table catalog
// ids stripped (run mt142-LIB-20260911T124916Z, HANDSHAKE_SURREAL_PREDECESSOR_INFO_FINGERPRINT_MISMATCH observed).
// MT-152 re-pin: it now also carries fems_workspace_write_anchors (run mt142-LIB-20260911T162250Z,
// HANDSHAKE_SURREAL_PREDECESSOR_INFO_FINGERPRINT_MISMATCH observed).
// MT-152 re-pin (I-152-2 sweep finding): it now also carries loom_folders.sibling_key and its
// UNIQUE index (run mt142-LIB-20260911T234013Z, HANDSHAKE_SURREAL_PREDECESSOR_INFO_FINGERPRINT_MISMATCH observed).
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
// Revision 177 (MT-230): the tables of deleted CastKit code are gone; a store of an older layout is refused, not upgraded.
pub const GENERATED_SURREALQL_SHA256: &str =
    "7b38a7355e7572daa73f50f815298d54b17bd55c04d13cd9815acba77918fecb";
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
// Revision 177 (MT-230): derived from the new schema text by the compiled parser; previous 8f705b71bb15e86ed1496a84f57f0c3a17aae94e2065149e271e38ee000e4d8b.
pub const DECLARATIVE_SCHEMA_CATALOG_SHA256: &str =
    "ed222026ac7682b36d2d7adbecf161a32746eab5d8608d0de26b1dc5f01497d4";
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
// Revision 177 (MT-230), MEASURED by the engine on two fresh stores with equal results; previous 6f3dfff2786829ca4c54d54680b763289cb17deaf82867ab1fe1d87cdaac4116.
pub const EXPECTED_SCHEMA_INFO_SHA256: &str = "1799bd7a787d1b68feb1913184412adc02a4e1769658c21e89906c4817578054";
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
// Revision 177 (MT-230), MEASURED by the engine on a fresh store; previous 2c79fb0ab54e1dd7df925283ef36d6d97e4084a6f9d8ee2e994803eaeb8047d3.
const PRODUCTION_ATELIER_CATALOG_SHA256: &str =
    "1ab7560c23d9f08c8249fb6490ed52716d3c4041eb63cfd6b5b5d6ce868fed10";
// MT-172 R52 re-pin, PROJECTED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 38558bd763c3ff7d879c91ff1ce4f8f8815f84ae0adbf05354f265c49f05f6d0.
// MT-172 R52 re-pin (body of fn::mt109_session_row_live), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous ece924e9bca87ffd107318842510d85c0af4ac00b6197bafb68bb55edebb7ab5.
// MT-172 lanes-10 a delegated login judges its own lineage with the rights of the rule, CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous bbc96713ff87a5af055a546a079a953c7adf9ce53b536389ba8578d3b1606a9c.
// Altered checkpoints and repeated designations (MT-172 lanes-17), CALCULATED from captured INFO rows and parser output, NOT MEASURED by the engine; previous 8519899ceb0fdc18487f4c56b6f61163972aea0403dda3cba3b6574534073be8.
// Revision 177 (MT-230), MEASURED by the engine on two fresh stores with equal results; previous 869e5e8a494e322fc109812d3c3a50bcd99617b47acb92e0409ea7b75b47fc51.
const EXPECTED_ATELIER_CATALOG_SHA256: &str =
    "2d81760bcd8e6f58b3b6e1bfffdad88385fd1b798a524e64db5a11beb3ba0b40";
const PENDING_SCHEMA_INFO_SHA256: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

const SCHEMA: &str = include_str!("schema.surql");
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
// MT-230 re-pin: -100 tables; the other counts below follow from the same source.
// Revision 178 (MT-230): -5 tables with 61 fields and 5 events (first-version notes and canvases), -1 function.
const TABLE_DEFINITION_COUNT: usize = 218;
// MT-141 V2-R2 re-pin: +2 fields (knowledge_crdt_ai_edit_proposals.applied_update_id /
// applied_update_sha256); pin_order and the quick-switcher kind unions changed in place.
// MT-158 re-pin: +2 fields (mt_iterations.owner_account_id, dependencies.owner_account_id; D-154-3
// extension).
// Revision 173: +9 (who made a workspace claim), +2 (automatic saves of a note), +1 (whose layout it is),
// +79 (MT-225).
const SOURCE_FIELD_DEFINITION_COUNT: usize = 2741;
const FLEXIBLE_WILDCARD_FIELD_DEFINITION_COUNT: usize = 166;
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
const INDEX_DEFINITION_COUNT: usize = 630;
const EVENT_DEFINITION_COUNT: usize = 44;
const VIEW_DEFINITION_COUNT: usize = 1;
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
const FUNCTION_DEFINITION_COUNT: usize = 186;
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
    "atelier_bulk_operation_receipt",
    "atelier_character",
    "atelier_character_tag",
    "atelier_ckc_search_projection",
    "atelier_collection",
    "atelier_collection_item",
    "atelier_collection_item_unlink_receipt",
    "atelier_command_corpus_blocked",
    "atelier_command_corpus_entry",
    "atelier_event",
    "atelier_image_import_request",
    "atelier_intake_batch",
    "atelier_intake_item",
    "atelier_intake_item_loom_projection",
    "atelier_intake_item_metadata",
    "atelier_intake_item_rejection_audit",
    "atelier_intake_request_guard",
    "atelier_media_asset",
    "atelier_media_asset_tag",
    "atelier_media_derivative",
    "atelier_media_review_metadata",
    "atelier_media_source_provenance_ref",
    "atelier_model_coordination_lease",
    "atelier_pose_rig",
    "atelier_pose_sidecar",
    "atelier_preference",
    "atelier_prompt_feedback_case",
    "atelier_prompt_feedback_export",
    "atelier_prompt_feedback_rewrite",
    "atelier_prompt_feedback_rule_pack",
    "atelier_prompt_feedback_verdict",
    "atelier_sheet_artifact_link",
    "atelier_sheet_field_value_projection",
    "atelier_sheet_version",
    "atelier_similarity_projection",
    "atelier_stealth_capture",
    "atelier_stealth_ref",
    "atelier_stealth_window",
    "atelier_tag",
    "atelier_tag_note",
    "atelier_trash_marker",
    "authenticated_sessions",
    "authorization_audit_events",
    "calendar_activity_spans",
    "calendar_events",
    "calendar_mutation_outbox",
    "calendar_sources",
    "dependencies",
    "distill_example",
    "distill_job",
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

impl SchemaState {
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
/// V1 fails closed for every other, divergent, or unknown lineage: a store of another layout is
/// refused without a change, because there is no upgrade path. The sole resumable
/// incomplete state is the exact-current `schema_applied` receipt written after committed DDL
/// (on a fresh store it commits in a final short transaction after every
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
                    Some(state) => {
                        return fail_closed(
                            &database,
                            format!(
                                "HANDSHAKE_SURREAL_SCHEMA_UNSUPPORTED_LINEAGE: This Handshake database was made by another version of Handshake (layout revision {}, this version needs {SCHEMA_REVISION}) and cannot be used. Nothing in it was changed. Move the database folder aside and start Handshake again; it then makes a new, empty database. Details: observed={state:?}",
                                state.revision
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
