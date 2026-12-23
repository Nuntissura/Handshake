//! WP-KERNEL-009 UserManual storage proof against embedded SurrealDB:
//! * MT-193 UserManualNamingMigrationPlan — plan coverage of every legacy
//!   `model_manual` file in the crate + deterministic alias resolution.
//! * MT-194 UserManualStorageModel — migration 0310 tables, idempotent seed,
//!   receipts, version metadata, ordered sections, tampered-child healing.
//! * MT-195 UserManualBuildUpdateRule — every declared WP-009 surface has
//!   manual coverage in the DATABASE, and removing coverage is DETECTED.
//!
//! No mocks: every test runs in a fresh isolated embedded store with the
//! canonical SurrealDB schema applied.

#[allow(dead_code)]
mod user_manual_support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use handshake_core::kernel::KernelEventType;
use handshake_core::model_manual::{model_manual, render_model_manual_markdown};
use handshake_core::storage::surreal::SurrealDatabase;
use handshake_core::storage::Database;
use handshake_core::user_manual::fixtures::{delete_page, insert_orphan_page};
use handshake_core::user_manual::freshness::{check_freshness, FreshnessVerdictKind};
use handshake_core::user_manual::migration_plan::naming_migration_plan;
use handshake_core::user_manual::registry::wp009_surface_registry;
use handshake_core::user_manual::seed::{corpus_hash, ensure_seeded, seed_corpus};
use handshake_core::user_manual::store::UserManualStore;
use handshake_core::user_manual::USER_MANUAL_VERSION;
use user_manual_support::manual_test_backend;

async fn manual_receipt_count(db: &SurrealDatabase) -> usize {
    let corpus = seed_corpus();
    let subjects = corpus
        .pages
        .iter()
        .map(|page| page.slug.as_str())
        .chain(std::iter::once(USER_MANUAL_VERSION));
    let mut count = 0;
    for subject in subjects {
        count += db
            .list_kernel_events_for_aggregate("user_manual_entry", subject)
            .await
            .expect("list manual receipt events")
            .iter()
            .filter(|event| event.event_type == KernelEventType::KnowledgeUserManualEntryRecorded)
            .count();
    }
    count
}

async fn manual_receipt_exists(db: &SurrealDatabase, event_id: &str) -> bool {
    let corpus = seed_corpus();
    let subjects = corpus
        .pages
        .iter()
        .map(|page| page.slug.as_str())
        .chain(std::iter::once(USER_MANUAL_VERSION));
    for subject in subjects {
        if db
            .list_kernel_events_for_aggregate("user_manual_entry", subject)
            .await
            .expect("list manual receipt events")
            .iter()
            .any(|event| {
                event.event_id == event_id
                    && event.event_type == KernelEventType::KnowledgeUserManualEntryRecorded
            })
        {
            return true;
        }
    }
    false
}

async fn page_receipt_count(db: &SurrealDatabase, slug: &str) -> usize {
    db.list_kernel_events_for_aggregate("user_manual_entry", slug)
        .await
        .expect("list page receipt events")
        .iter()
        .filter(|event| event.event_type == KernelEventType::KnowledgeUserManualEntryRecorded)
        .count()
}

fn mt022_fixture_page(slug: &str, variant: &str) -> handshake_core::user_manual::store::NewUserManualPage {
    use handshake_core::user_manual::store::{NewManualSection, NewUserManualPage};
    NewUserManualPage {
        slug: slug.to_owned(),
        title: format!("Predecessor-bound manual {variant}"),
        page_kind: "surface_guide",
        audience: "model",
        spec_anchors: vec![format!("MT-022-AC9-{variant}")],
        sections: vec![NewManualSection {
            section_kind: "purpose",
            title: "Purpose".to_owned(),
            body_md: format!("Product-global UserManual transition {variant}."),
            body_json: None,
        }],
        anchors: Vec::new(),
    }
}

/// MT-172 batch-11 item 5 (WP-1 98efa4d0 tests/user_manual_storage_tests.rs:331-430): an
/// identical committed retry appends no receipt, and a receipt already committed for the same
/// predecessor-fingerprinted mutation (a concurrent stale writer) makes the write fail closed
/// without materializing the page.
#[tokio::test]
async fn mt022_page_receipt_retry_is_stable_and_orphan_receipt_fails_closed() {
    let backend = manual_test_backend().await.expect("manual backend");
    let store = UserManualStore::new(&backend.db);
    let page = mt022_fixture_page("fixture-receipt-retry", "retry");

    let (page_id, changed) = store
        .upsert_page(&page, USER_MANUAL_VERSION, "current")
        .await
        .expect("commit page mutation");
    assert!(changed);
    let first = store
        .get_page_by_slug(&page.slug)
        .await
        .expect("read committed page")
        .expect("committed page exists")
        .0;
    let first_receipt = first
        .ledger_event_id
        .clone()
        .expect("committed page carries receipt evidence");
    let receipts_before_retry = page_receipt_count(&backend.db, &page.slug).await;
    assert_eq!(receipts_before_retry, 1);

    let retried = store
        .upsert_page(&page, USER_MANUAL_VERSION, "current")
        .await
        .expect("retry identical committed mutation");
    assert_eq!(retried, (page_id, false));
    let after_retry = store
        .get_page_by_slug(&page.slug)
        .await
        .expect("read retried page")
        .expect("retried page exists")
        .0;
    assert_eq!(after_retry.ledger_event_id.as_deref(), Some(first_receipt.as_str()));
    assert_eq!(
        page_receipt_count(&backend.db, &page.slug).await,
        receipts_before_retry,
        "identical committed retry must not append evidence"
    );

    let orphan_page = mt022_fixture_page("fixture-orphan-receipt", "orphan");
    let orphan_receipt =
        handshake_core::user_manual::fixtures::inject_page_receipt_without_mutation(
            &backend.db,
            &orphan_page,
        )
        .await
        .expect("inject bounded orphan receipt counterfactual");
    assert!(
        manual_receipt_exists_for(&backend.db, &orphan_page.slug, &orphan_receipt).await,
        "orphan receipt canonical re-read"
    );
    let error = store
        .upsert_page(&orphan_page, USER_MANUAL_VERSION, "current")
        .await
        .expect_err("receipt without mutation must fail closed");
    assert!(
        error
            .to_string()
            .contains("receipt already exists without this mutation"),
        "unexpected fail-closed error: {error}"
    );
    assert!(store
        .get_page_by_slug(&orphan_page.slug)
        .await
        .expect("read absent orphan-receipt page")
        .is_none());
    assert_eq!(page_receipt_count(&backend.db, &orphan_page.slug).await, 1);
}

async fn manual_receipt_exists_for(db: &SurrealDatabase, slug: &str, event_id: &str) -> bool {
    db.list_kernel_events_for_aggregate("user_manual_entry", slug)
        .await
        .expect("list page receipt events")
        .iter()
        .any(|event| {
            event.event_id == event_id
                && event.event_type == KernelEventType::KnowledgeUserManualEntryRecorded
        })
}

/// MT-172 batch-11 item 5 (WP-1 98efa4d0 tests/user_manual_storage_tests.rs:445-560): A -> B ->
/// A transitions each append exactly one receipt, because the second A is bound to predecessor B
/// and therefore derives a different mutation key than the first A; identical retries append none.
#[tokio::test]
async fn mt022_product_global_a_b_a_retry_and_predecessor_receipts() {
    let backend = manual_test_backend().await.expect("manual backend");
    let store = UserManualStore::new(&backend.db);
    let slug = "fixture-predecessor-bound-reopen";
    let page_a = mt022_fixture_page(slug, "A");
    let page_b = mt022_fixture_page(slug, "B");

    let (page_id, changed) = store
        .upsert_page(&page_a, USER_MANUAL_VERSION, "current")
        .await
        .expect("commit first A");
    assert!(changed);
    let first_a_receipt = store
        .get_page_by_slug(slug)
        .await
        .expect("read first A")
        .expect("first A exists")
        .0
        .ledger_event_id
        .expect("first A has canonical receipt");
    let after_first_a = page_receipt_count(&backend.db, slug).await;
    assert_eq!(
        store
            .upsert_page(&page_a, USER_MANUAL_VERSION, "current")
            .await
            .expect("retry first A"),
        (page_id.clone(), false)
    );
    assert_eq!(page_receipt_count(&backend.db, slug).await, after_first_a);

    assert_eq!(
        store
            .upsert_page(&page_b, USER_MANUAL_VERSION, "current")
            .await
            .expect("commit B"),
        (page_id.clone(), true)
    );
    let b_receipt = store
        .get_page_by_slug(slug)
        .await
        .expect("read B")
        .expect("B exists")
        .0
        .ledger_event_id
        .expect("B has canonical receipt");
    assert_ne!(b_receipt, first_a_receipt);
    let after_b = page_receipt_count(&backend.db, slug).await;
    assert_eq!(after_b, after_first_a + 1);
    assert_eq!(
        store
            .upsert_page(&page_b, USER_MANUAL_VERSION, "current")
            .await
            .expect("retry B"),
        (page_id.clone(), false)
    );
    assert_eq!(page_receipt_count(&backend.db, slug).await, after_b);

    assert_eq!(
        store
            .upsert_page(&page_a, USER_MANUAL_VERSION, "current")
            .await
            .expect("commit predecessor-bound second A"),
        (page_id.clone(), true)
    );
    let second_a_receipt = store
        .get_page_by_slug(slug)
        .await
        .expect("read second A")
        .expect("second A exists")
        .0
        .ledger_event_id
        .expect("second A has canonical receipt");
    assert_ne!(second_a_receipt, first_a_receipt);
    assert_ne!(second_a_receipt, b_receipt);
    let after_second_a = page_receipt_count(&backend.db, slug).await;
    assert_eq!(after_second_a, after_b + 1);
    assert_eq!(
        store
            .upsert_page(&page_a, USER_MANUAL_VERSION, "current")
            .await
            .expect("retry second A"),
        (page_id, false)
    );
    assert_eq!(page_receipt_count(&backend.db, slug).await, after_second_a);
}

/// Deletes child rows behind the store's back. Their page row and its content hash stay as they were.
async fn delete_child_rows(db: &SurrealDatabase, table: &str, row_ids: &[&str]) {
    let table = db
        .storage()
        .test_inspector()
        .table_selector(table)
        .await
        .expect("select the child table");
    let mutator = db.storage().test_mutator();
    for row_id in row_ids {
        mutator
            .delete_row(&table, *row_id)
            .await
            .expect("delete one child row");
    }
}

async fn page_hashes(store: &UserManualStore<'_>) -> Vec<(String, String)> {
    store
        .list_pages(None, None, i64::MAX)
        .await
        .expect("list manual pages")
        .into_iter()
        .map(|page| (page.slug, page.content_hash))
        .collect()
}

async fn remove_route_anchor_via_typed_store(db: &SurrealDatabase, route: &str) -> bool {
    // Rewrite every canonical page that carries this route anchor through the
    // typed API with the anchor removed, which also changes the page hash. A
    // surface counts as covered while ANY page anchors it, so removing it from
    // one page of two proves nothing.
    let mut corpus = seed_corpus();
    let store = UserManualStore::new(db);
    let mut removed_from_pages = 0usize;
    let mut changed_any = false;
    for page in corpus.pages.iter_mut() {
        let before = page.anchors.len();
        page.anchors
            .retain(|anchor| !(anchor.anchor_kind == "http_route" && anchor.anchor_value == route));
        if page.anchors.len() == before {
            continue;
        }
        removed_from_pages += 1;
        let (_, changed) = store
            .upsert_page(page, USER_MANUAL_VERSION, "current")
            .await
            .expect("remove route anchor through typed store");
        changed_any |= changed;
    }
    assert!(
        removed_from_pages > 0,
        "route anchor {route} exists in the seed corpus"
    );
    changed_any
}

// ---------------------------------------------------------------------------
// MT-193: the naming migration plan is complete and deterministic.
// ---------------------------------------------------------------------------

fn collect_model_manual_files(dir: &Path, hits: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_model_manual_files(&path, hits);
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.contains("model_manual"))
        {
            hits.push(path);
        }
    }
}

/// MT-193: every `*model_manual*` source file in this crate is covered by a
/// migration-plan row. A NEW legacy-named file without a plan row fails here
/// — the split-brain door stays closed.
#[test]
fn mt193_every_legacy_model_manual_file_is_plan_covered() {
    let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_model_manual_files(&crate_root.join("src"), &mut files);
    collect_model_manual_files(&crate_root.join("tests"), &mut files);
    assert!(
        !files.is_empty(),
        "expected legacy model_manual files during the bridge phase"
    );

    let plan = naming_migration_plan();
    for file in files {
        let rel = file
            .strip_prefix(&crate_root)
            .expect("file under crate root")
            .to_string_lossy()
            .replace('\\', "/");
        let repo_rel = format!("src/backend/handshake_core/{rel}");
        let covered = plan.rows.iter().any(|row| {
            repo_rel.starts_with(row.legacy_path.trim_end_matches('/'))
                || row
                    .legacy_path
                    .trim_end_matches('/')
                    .ends_with(rel.as_str())
        });
        assert!(
            covered,
            "legacy file {repo_rel} has NO naming-migration plan row (MT-193): \
             add a PlanRow before introducing new model_manual surfaces"
        );
    }
}

/// MT-193: the legacy generated projection may remain only as a compatibility
/// projection. It must not tell no-context readers that ModelManual is still
/// the canonical authority.
#[test]
fn mt193_generated_model_manual_projection_names_usermanual_authority() {
    fn has_stale_manual_version_phrase(haystack: &str, phrase: &str) -> bool {
        let mut offset = 0;
        while let Some(relative) = haystack[offset..].find(phrase) {
            let index = offset + relative;
            let has_user_prefix = index >= 5 && &haystack[index - 5..index] == "USER_";
            if !has_user_prefix {
                return true;
            }
            offset = index + phrase.len();
        }
        false
    }

    let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = crate_root
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .expect("crate is under repo/src/backend/handshake_core");
    let projection = std::fs::read_to_string(repo_root.join("app/MODEL_MANUAL.md"))
        .expect("read generated legacy projection");

    assert!(
        projection.contains(
            "This legacy ModelManual projection is a compatibility artifact. UserManual is canonical."
        ),
        "legacy projection must name UserManual as canonical authority"
    );
    assert!(
        !projection.contains("The Rust ModelManual manifest remains canonical."),
        "legacy projection still claims ModelManual is canonical"
    );
    assert!(
        projection
            .contains("HBR-MAN-001 requires every wired surface diff to update UserManual content"),
        "legacy HBR-MAN wording must point at UserManual"
    );
    let stale_hbr_phrases = [
        "without a MANUAL_VERSION bump",
        "wired-surface diff without a MANUAL_VERSION bump",
        "MANUAL_VERSION not bumped",
        "MANUAL_VERSION not bumped after a wired-surface diff",
        "Bump MANUAL_VERSION in the same commit as the wired-surface diff",
        "current MANUAL_VERSION",
        "Confirm MANUAL_VERSION was bumped on the wired-surface diff",
    ];
    for phrase in stale_hbr_phrases {
        assert!(
            !has_stale_manual_version_phrase(&projection, phrase),
            "legacy projection still carries stale HBR-MAN-001 guidance: {phrase}"
        );
    }

    let rendered = render_model_manual_markdown(model_manual());
    assert!(
        rendered.contains(
            "This legacy ModelManual projection is a compatibility artifact. UserManual is canonical."
        ),
        "legacy projection generator must name UserManual as canonical authority"
    );
    assert!(
        !rendered.contains("The Rust ModelManual manifest remains canonical."),
        "legacy projection generator still claims ModelManual is canonical"
    );
    assert!(
        rendered
            .contains("HBR-MAN-001 requires every wired surface diff to update UserManual content"),
        "legacy source constraint must point at UserManual before regeneration"
    );
    for phrase in stale_hbr_phrases {
        assert!(
            !has_stale_manual_version_phrase(&rendered, phrase),
            "legacy projection generator still carries stale HBR-MAN-001 guidance: {phrase}"
        );
    }
}

/// MT-193 + MT-203 (data layer): seeded aliases resolve deterministically —
/// route aliases point at registered /usermanual surfaces, page aliases point
/// at stored pages. An alias that resolves to nothing is split-brain.
#[tokio::test]
async fn mt193_every_legacy_alias_resolves_to_canonical() {
    let backend = manual_test_backend().await.expect("open embedded backend");
    ensure_seeded(&backend.db).await.expect("seed corpus");
    let store = UserManualStore::new(&backend.db);

    let aliases = store.list_legacy_aliases().await.expect("list aliases");
    assert!(
        aliases.len() >= 6,
        "expected at least the 3 Tauri + 3 IPC legacy aliases, got {}",
        aliases.len()
    );
    let registered_routes: BTreeSet<&str> =
        wp009_surface_registry().iter().map(|s| s.route).collect();
    for alias in &aliases {
        match alias.canonical_kind.as_str() {
            "route" => assert!(
                registered_routes.contains(alias.canonical_ref.as_str()),
                "alias {} -> route {} is not a registered surface",
                alias.alias,
                alias.canonical_ref
            ),
            "page" => assert!(
                store
                    .get_page_by_slug(&alias.canonical_ref)
                    .await
                    .expect("page lookup")
                    .is_some(),
                "alias {} -> page {} does not exist",
                alias.alias,
                alias.canonical_ref
            ),
            "tool" => assert!(
                store
                    .get_tool_entry(&alias.canonical_ref)
                    .await
                    .expect("tool lookup")
                    .is_some(),
                "alias {} -> tool {} does not exist",
                alias.alias,
                alias.canonical_ref
            ),
            other => panic!("unknown canonical_kind {other}"),
        }
        assert!(alias
            .deprecation_note
            .contains("Deprecated since UserManual"));
    }
    // The exact legacy callables stay mapped.
    let names: BTreeSet<&str> = aliases.iter().map(|a| a.alias.as_str()).collect();
    for expected in [
        "model_manual_get",
        "model_manual_list_commands",
        "model_manual_search",
        "kernel.model_manual.get",
        "kernel.model_manual.list_commands",
        "kernel.model_manual.search",
    ] {
        assert!(names.contains(expected), "missing alias row {expected}");
    }
}

// ---------------------------------------------------------------------------
// MT-194: storage model.
// ---------------------------------------------------------------------------

/// MT-194: migration 0310 creates the seven user_manual_* tables.
#[tokio::test]
async fn mt194_migration_0310_creates_user_manual_tables() {
    let backend = manual_test_backend().await.expect("open embedded backend");
    ensure_seeded(&backend.db).await.expect("seed");
    let store = UserManualStore::new(&backend.db);
    let pages = store
        .list_pages(None, None, 500)
        .await
        .expect("read user_manual_pages through typed store");
    let page_id = pages.first().expect("seeded page").page_id.clone();
    assert!(
        store.sections_for(&page_id).await.is_ok(),
        "user_manual_sections is not readable through typed store"
    );
    assert!(
        store.anchors_by_kind("http_route").await.is_ok(),
        "user_manual_anchors is not readable through typed store"
    );
    assert!(
        store.list_tool_entries(None, None, 500).await.is_ok(),
        "user_manual_tool_entries is not readable through typed store"
    );
    assert!(
        store.list_feature_entries(500).await.is_ok(),
        "user_manual_feature_entries is not readable through typed store"
    );
    assert!(
        store.get_version(USER_MANUAL_VERSION).await.is_ok(),
        "user_manual_versions is not readable through typed store"
    );
    assert!(
        store.list_legacy_aliases().await.is_ok(),
        "user_manual_legacy_aliases is not readable through typed store"
    );
}

/// MT-194: seeding is idempotent (hash short-circuit), receipts are appended
/// per changed page on the FIRST run and NOT spammed on re-seed.
#[tokio::test]
async fn mt194_seed_is_idempotent_and_receipted() {
    let backend = manual_test_backend().await.expect("open embedded backend");
    let first = ensure_seeded(&backend.db).await.expect("first seed");
    assert_eq!(
        first.pages_changed, first.pages_total,
        "first seed writes all pages"
    );
    assert!(
        first.tools_total > 100,
        "registry + legacy catalog expected (got {})",
        first.tools_total
    );
    assert!(first.version_receipt_event_id.is_some());

    let receipts_after_first = manual_receipt_count(&backend.db).await;
    // One receipt per seeded page + one corpus summary receipt.
    assert_eq!(
        receipts_after_first,
        first.pages_total + 1,
        "expected one receipt per page plus the corpus receipt"
    );

    let second = ensure_seeded(&backend.db).await.expect("second seed");
    assert_eq!(
        second.pages_changed, 0,
        "re-seed must short-circuit on content hash"
    );
    assert_eq!(second.tools_changed, 0);
    assert_eq!(second.features_changed, 0);
    assert!(
        second.version_receipt_event_id.is_none(),
        "no-change reseed must not receipt"
    );

    let receipts_after_second = manual_receipt_count(&backend.db).await;
    assert_eq!(
        receipts_after_first, receipts_after_second,
        "idempotent reseed appended receipts"
    );
}

/// MT-194: version metadata row carries the corpus hash, counts, and a
/// resolvable EventLedger receipt id.
#[tokio::test]
async fn mt194_seed_records_version_metadata() {
    let backend = manual_test_backend().await.expect("open embedded backend");
    let report = ensure_seeded(&backend.db).await.expect("seed");
    let store = UserManualStore::new(&backend.db);
    let version = store
        .get_version(USER_MANUAL_VERSION)
        .await
        .expect("version query")
        .expect("version row exists");
    assert_eq!(version.seed_content_hash, corpus_hash(&seed_corpus()));
    assert_eq!(version.page_count as usize, report.pages_total);
    assert_eq!(version.tool_count as usize, report.tools_total);
    assert_eq!(version.feature_count as usize, report.features_total);
    let receipt_id = version.ledger_event_id.expect("version receipt id");

    let exists = manual_receipt_exists(&backend.db, &receipt_id).await;
    assert!(
        exists,
        "version receipt {receipt_id} not in kernel_event_ledger"
    );
}

/// MT-194: page reads return ordered sections and anchors; tampered child rows
/// are healed by reseed, also when the page hash still matches.
#[tokio::test]
async fn mt194_sections_ordered_and_tampered_children_heal() {
    let backend = manual_test_backend().await.expect("open embedded backend");
    ensure_seeded(&backend.db).await.expect("seed");
    let store = UserManualStore::new(&backend.db);
    let (page, sections, anchors) = store
        .get_page_by_slug("manual-toc")
        .await
        .expect("toc query")
        .expect("manual-toc seeded");
    assert_eq!(page.manual_version, USER_MANUAL_VERSION);
    assert!(!sections.is_empty());
    for (index, section) in sections.iter().enumerate() {
        assert_eq!(
            section.position as usize, index,
            "sections must come back ordered"
        );
    }
    assert!(!anchors.is_empty());

    // Tamper: delete the page's sections WITHOUT touching the page hash.
    let section_ids: Vec<&str> = sections
        .iter()
        .map(|section| section.section_id.as_str())
        .collect();
    delete_child_rows(&backend.db, "user_manual_sections", &section_ids).await;
    let (gutted_page, gutted_sections, _) = store
        .get_page_by_slug("manual-toc")
        .await
        .expect("read the gutted page")
        .expect("the page row stays");
    assert_eq!(
        gutted_page.content_hash, page.content_hash,
        "the page hash stays as it was"
    );
    assert!(gutted_sections.is_empty(), "every section is deleted");

    let report = ensure_seeded(&backend.db).await.expect("healing reseed");
    assert!(
        report.pages_changed >= 1,
        "reseed must heal the gutted page"
    );
    let (_, healed_sections, _) = store
        .get_page_by_slug("manual-toc")
        .await
        .expect("re-query the gutted page")
        .expect("page still there");
    assert_eq!(healed_sections, sections, "sections restored");

    // Tamper: alter one child through the typed page upsert, which also
    // updates the page hash.
    let mut tampered_page = seed_corpus()
        .pages
        .into_iter()
        .find(|candidate| candidate.slug == "manual-toc")
        .expect("manual-toc exists in seed corpus");
    tampered_page.sections[0].title = "tampered child section".to_owned();
    assert_eq!(
        store
            .upsert_page(&tampered_page, USER_MANUAL_VERSION, "current")
            .await
            .expect("tamper child through typed store")
            .1,
        true,
        "typed tamper must rewrite the page and child rows"
    );

    let report = ensure_seeded(&backend.db).await.expect("healing reseed");
    assert!(
        report.pages_changed >= 1,
        "reseed must heal the gutted page"
    );
    let (_, healed_sections, _) = store
        .get_page_by_slug("manual-toc")
        .await
        .expect("re-query")
        .expect("page still there");
    assert_eq!(healed_sections.len(), sections.len(), "sections restored");
}

// ---------------------------------------------------------------------------
// MT-195: the build-update rule.
// ---------------------------------------------------------------------------

/// MT-195: in a seeded database, EVERY declared WP-009 surface has at least
/// one http_route anchor on a manual page (build-rule law, spec 10.15.8).
#[tokio::test]
async fn mt195_every_registry_surface_has_db_coverage() {
    let backend = manual_test_backend().await.expect("open embedded backend");
    ensure_seeded(&backend.db).await.expect("seed");
    let store = UserManualStore::new(&backend.db);
    let anchors = store
        .anchors_by_kind("http_route")
        .await
        .expect("route anchors");
    let covered: BTreeSet<(String, String)> = anchors
        .iter()
        .map(|a| (a.http_method.clone(), a.anchor_value.clone()))
        .collect();
    for surface in wp009_surface_registry() {
        assert!(
            covered.contains(&(surface.method.to_string(), surface.route.to_string())),
            "surface {} {} ({}) has no manual coverage in the database",
            surface.method,
            surface.route,
            surface.surface_id
        );
    }
    // The tool catalog covers the registry too.
    for surface in wp009_surface_registry() {
        assert!(
            store
                .get_tool_entry(surface.surface_id)
                .await
                .expect("tool lookup")
                .is_some(),
            "surface {} missing from the tool catalog",
            surface.surface_id
        );
    }
}

/// MT-195 negative: removing a surface's coverage is DETECTED (the gate can
/// actually fail) — freshness flips to uncovered_surface for that route.
#[tokio::test]
async fn mt195_uncovered_surface_detection_fires() {
    let backend = manual_test_backend().await.expect("open embedded backend");
    ensure_seeded(&backend.db).await.expect("seed");
    let store = UserManualStore::new(&backend.db);

    let victim = "/knowledge/code/symbols";

    // The anchor rows go, every page hash stays: only the comparison of the
    // child rows can make the reseed rewrite the pages.
    let anchors: Vec<_> = store
        .anchors_by_kind("http_route")
        .await
        .expect("route anchors")
        .into_iter()
        .filter(|anchor| anchor.anchor_value == victim)
        .collect();
    assert!(!anchors.is_empty(), "fixture must remove real route coverage");
    let anchor_ids: Vec<&str> = anchors
        .iter()
        .map(|anchor| anchor.anchor_id.as_str())
        .collect();
    let hashes = page_hashes(&store).await;
    delete_child_rows(&backend.db, "user_manual_anchors", &anchor_ids).await;
    assert_eq!(
        page_hashes(&store).await,
        hashes,
        "every page hash stays as it was"
    );
    assert_uncovered_until_reseeded(&backend.db, victim).await;

    // The same removal through the typed page upsert, which changes the page hash.
    assert_eq!(
        remove_route_anchor_via_typed_store(&backend.db, victim).await,
        true,
        "typed fixture must remove one route-coverage anchor"
    );
    assert_uncovered_until_reseeded(&backend.db, victim).await;
}

async fn assert_uncovered_until_reseeded(db: &SurrealDatabase, victim: &str) {
    let report = check_freshness(db).await.expect("freshness");
    assert!(!report.fresh, "gutted coverage must not report fresh");
    assert!(
        report.verdicts.iter().any(|v| {
            v.kind == FreshnessVerdictKind::UncoveredSurface && v.subject.contains(victim)
        }),
        "expected uncovered_surface verdict for {victim}; got {:?}",
        report
            .verdicts
            .iter()
            .filter(|v| v.kind.is_problem())
            .collect::<Vec<_>>()
    );

    // Healing: reseed restores coverage.
    ensure_seeded(db).await.expect("healing reseed");
    let healed = check_freshness(db)
        .await
        .expect("freshness after heal");
    assert!(
        !healed
            .verdicts
            .iter()
            .any(|v| v.kind == FreshnessVerdictKind::UncoveredSurface),
        "reseed must restore registry coverage"
    );
}

/// MT-204: freshness covers the full seed corpus, not just page rows. Tool,
/// feature, and legacy-alias row tampering must be visible because those rows
/// are operator/model navigation authority too.
#[tokio::test]
async fn mt204_freshness_detects_non_page_corpus_tampering() {
    let backend = manual_test_backend().await.expect("open embedded backend");
    ensure_seeded(&backend.db).await.expect("seed");
    let store = UserManualStore::new(&backend.db);

    let corpus = seed_corpus();
    let tool_id = corpus
        .tools
        .first()
        .expect("seed has tool entries")
        .tool_id
        .clone();
    let feature_id = corpus
        .features
        .first()
        .expect("seed has feature entries")
        .feature_id
        .clone();
    let alias = corpus
        .aliases
        .first()
        .expect("seed has legacy aliases")
        .alias
        .clone();

    let mut tool = store
        .get_tool_entry(&tool_id)
        .await
        .expect("read tool before tamper")
        .expect("seeded tool exists");
    tool.description = "tampered visible tool description".to_owned();
    assert_eq!(
        store
            .upsert_tool_entry(&tool)
            .await
            .expect("tamper tool through typed store"),
        true,
        "typed fixture must update one tool entry"
    );

    let mut feature = store
        .get_feature_entry(&feature_id)
        .await
        .expect("read feature before tamper")
        .expect("seeded feature exists");
    feature.description = "tampered visible feature description".to_owned();
    assert_eq!(
        store
            .upsert_feature_entry(&feature)
            .await
            .expect("tamper feature through typed store"),
        true,
        "typed fixture must update one feature entry"
    );

    let mut alias_row = store
        .get_legacy_alias(&alias)
        .await
        .expect("read alias before tamper")
        .expect("seeded alias exists");
    alias_row.canonical_ref = "tampered-alias-target".to_owned();
    assert_eq!(
        store
            .upsert_legacy_alias(&alias_row)
            .await
            .expect("tamper alias through typed store"),
        true,
        "typed fixture must update one legacy alias"
    );

    let report = check_freshness(&backend.db).await.expect("freshness");
    assert!(
        !report.fresh,
        "non-page corpus tampering must make the manual stale"
    );
    assert!(
        report
            .verdicts
            .iter()
            .any(|v| v.kind == FreshnessVerdictKind::StaleToolEntry && v.subject == tool_id),
        "tampered tool entry must yield stale_tool_entry; got {:?}",
        report.verdicts
    );
    assert!(
        report.verdicts.iter().any(|v| {
            v.kind == FreshnessVerdictKind::StaleFeatureEntry && v.subject == feature_id
        }),
        "tampered feature entry must yield stale_feature_entry; got {:?}",
        report.verdicts
    );
    assert!(
        report
            .verdicts
            .iter()
            .any(|v| v.kind == FreshnessVerdictKind::StaleLegacyAlias && v.subject == alias),
        "tampered alias row must yield stale_legacy_alias; got {:?}",
        report.verdicts
    );

    let healed = ensure_seeded(&backend.db).await.expect("healing reseed");
    assert!(
        healed.tools_changed >= 1,
        "reseed must heal visible tool row drift even when content_hash was unchanged"
    );
    assert!(
        healed.features_changed >= 1,
        "reseed must heal visible feature row drift even when content_hash was unchanged"
    );
    assert!(
        healed.aliases_changed >= 1,
        "reseed must heal visible alias row drift"
    );
    let fresh = check_freshness(&backend.db)
        .await
        .expect("freshness after heal");
    assert!(
        fresh.fresh,
        "reseed must restore full corpus freshness: {:?}",
        fresh.verdicts
    );
}

/// MT-172 (98efa4d0 user_manual/freshness.rs:287-310): one stored page that the seed does not
/// declare makes the manual not fresh. Resync removes a built-in one with a receipt, also when the
/// same page came back in between, and keeps a runtime edit, which stays reported.
#[tokio::test]
async fn mt204_freshness_reports_a_surplus_page_and_resync_clears_it() {
    let backend = manual_test_backend().await.expect("open embedded backend");
    ensure_seeded(&backend.db).await.expect("seed");
    let clean = check_freshness(&backend.db).await.expect("freshness");
    assert!(clean.fresh, "seeded manual must start fresh: {clean:?}");
    let store = UserManualStore::new(&backend.db);
    let surplus = mt022_fixture_page("fixture-surplus-page", "surplus");

    for round in 1..=2 {
        let (_, stored) = store
            .upsert_page(&surplus, USER_MANUAL_VERSION, "current")
            .await
            .expect("store one surplus page");
        assert!(stored, "round {round}: the surplus page is stored");
        let report = check_freshness(&backend.db).await.expect("freshness with surplus");
        assert!(!report.fresh, "round {round}: a surplus page reported fresh");
        let problems: Vec<_> = report.verdicts.iter().filter(|v| v.kind.is_problem()).collect();
        assert_eq!(problems.len(), 1, "round {round}: {problems:?}");
        assert_eq!(problems[0].kind, FreshnessVerdictKind::StaleContent);
        assert_eq!(problems[0].subject, surplus.slug);

        let resync = ensure_seeded(&backend.db).await.expect("resync");
        assert_eq!((resync.pages_changed, resync.pages_removed), (0, 1));
        assert!(resync.version_receipt_event_id.is_some());
        assert!(store
            .get_page_by_slug(&surplus.slug)
            .await
            .expect("read removed page")
            .is_none());
        assert_eq!(
            page_receipt_count(&backend.db, &surplus.slug).await,
            2 * round,
            "round {round}: one receipt for the page and one for its removal"
        );
        let healed = check_freshness(&backend.db).await.expect("freshness after resync");
        assert!(healed.fresh, "round {round}: {:?}", healed.verdicts);
    }

    let runtime_edit = insert_orphan_page(&backend.db).await.expect("store a runtime edit");
    let resync = ensure_seeded(&backend.db).await.expect("resync beside a runtime edit");
    assert_eq!(resync.pages_removed, 0, "resync never removes a runtime edit");
    let report = check_freshness(&backend.db).await.expect("freshness with a runtime edit");
    assert!(!report.fresh);
    assert!(report.verdicts.iter().any(|v| {
        v.kind == FreshnessVerdictKind::StaleContent
            && v.subject == runtime_edit
            && v.detail.contains("runtime_edit")
    }));
    assert_eq!(delete_page(&backend.db, &runtime_edit).await.expect("delete it"), 1);
    assert!(check_freshness(&backend.db).await.expect("final freshness").fresh);
}

/// MT-194: bounded search finds seeded content; LIKE wildcards are escaped
/// (a '%' query is literal, not match-everything).
#[tokio::test]
async fn mt194_search_is_bounded_and_literal() {
    let backend = manual_test_backend().await.expect("open embedded backend");
    ensure_seeded(&backend.db).await.expect("seed");
    let store = UserManualStore::new(&backend.db);

    let hits = store.search("embedded SurrealDB", 25).await.expect("search");
    assert!(!hits.is_empty(), "seeded corpus mentions the embedded SurrealDB");
    assert!(hits.len() <= 25);

    let nonsense = store
        .search("zzz-no-such-term-anywhere", 25)
        .await
        .expect("nonsense search");
    assert!(nonsense.is_empty());

    let pages_total = store
        .list_pages(None, None, 500)
        .await
        .expect("pages")
        .len();
    let wildcard = store.search("%", 500).await.expect("wildcard search");
    assert!(
        wildcard.len() < pages_total,
        "'%' must be a literal character, not a match-everything pattern"
    );
}
