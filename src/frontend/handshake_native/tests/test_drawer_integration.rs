//! WP-KERNEL-011 MT-023 (C6) — PROOF-023-3 live integration against a REAL SurrealDB-backed
//! handshake_core server. `#[ignore]` by default; the shared fixture attaches to `HSK_TEST_BASE` or
//! starts `HSK_TEST_BACKEND_BIN` (see backend_proof_support):
//!
//! ```text
//! cargo test -p handshake-native --test test_drawer_integration -- --ignored
//! ```
//!
//! Each test signs in with the fixture's proof account and works in a workspace of its own, on a note it
//! creates there (the contract's example uses a `list`, but `list` is not a real `LoomBlockContentType`;
//! the verified note view is the honest equivalent, see the MT-023 deviation notes). Asserts the Notes
//! card badge count is >= 1 within 3 seconds, proving the REAL off-thread fetch path resolves against the
//! real SurrealDB/EventLedger backend.
//!
//! HBR-INT: this is the integration test the MT-023 contract mandates, marked `#[ignore]` so the default
//! `cargo test` run (no backend) does not depend on a running server.

mod backend_proof_support;

use backend_proof_support::{require_live_backend, LiveBackend};
use handshake_native::backend_client::{
    DrawerActionCell, DrawerActionClient, DrawerDataCell, DrawerDataClient, DrawerDataKind,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A note of the test's own in the fixture's workspace; returns its block id.
fn create_note(live: &LiveBackend) -> String {
    let block = live.post_json(
        &format!("/workspaces/{}/loom/blocks", live.workspace_id),
        &serde_json::json!({"content_type": "note", "title": "MT-127 drawer proof note"}),
    );
    block["block_id"]
        .as_str()
        .expect("Loom block create returns block_id")
        .to_owned()
}

#[test]
#[ignore = "needs a live handshake_core: HSK_TEST_BASE or HSK_TEST_BACKEND_BIN"]
fn notes_card_badge_count_is_at_least_one_from_real_surrealdb() {
    let live = require_live_backend();
    let workspace_id = live.workspace_id.clone();
    create_note(&live);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("build multi-thread runtime");

    let client = DrawerDataClient::new(live.base.clone(), rt.handle().clone())
        .with_authenticated_context(live.account());
    let cell: DrawerDataCell = Arc::new(Mutex::new(None));

    // The SAME off-thread fetch the open drawer fires.
    client.fetch_count(&workspace_id, DrawerDataKind::Notes, cell.clone());

    // Poll the delivery cell for up to 3 seconds (the contract's bound).
    let deadline = Instant::now() + Duration::from_secs(3);
    let delivered = loop {
        if let Some(v) = cell.lock().unwrap().take() {
            break v;
        }
        if Instant::now() > deadline {
            panic!("Notes card fetch did not deliver within 3s");
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    let (kind, result) = delivered;
    assert_eq!(kind, DrawerDataKind::Notes);
    let data = result.expect("Notes count fetch succeeded against the real backend");
    assert!(
        data.badge_count >= 1,
        "expected >= 1 note block in workspace {workspace_id}, got badge_count {}",
        data.badge_count
    );
    println!(
        "PASS: Notes card badge_count = {} from real SurrealDB-backed /loom/views/all?content_type=note",
        data.badge_count
    );
}

/// WP-KERNEL-011 MT-024 (C6) — PROOF-024-3: the REAL Stow dispatch path against a live SurrealDB-backed
/// handshake_core. Tags a known block into the workspace `stash` TagHub via `POST /loom/edges` and
/// asserts the backend accepts it (2xx). `#[ignore]` by default; run with a live backend:
///
/// ```text
/// cargo test -p handshake-native --test test_drawer_integration -- --ignored
/// ```
///
/// The block that is stowed is a note the test creates in the fixture's workspace.
/// HBR-INT: the integration test the MT-024 contract mandates for a persisting card action.
#[test]
#[ignore = "needs a live handshake_core: HSK_TEST_BASE or HSK_TEST_BACKEND_BIN"]
fn stow_dispatch_tags_block_into_stash_hub_on_real_surrealdb() {
    let live = require_live_backend();
    let workspace_id = live.workspace_id.clone();
    let block_id = create_note(&live);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("build multi-thread runtime");

    let client = DrawerActionClient::new(live.base.clone(), rt.handle().clone())
        .with_authenticated_context(live.account());
    let cell: DrawerActionCell = Arc::new(Mutex::new(None));

    // The SAME off-thread dispatch apply_drawer_action(Stow) fires.
    client.stow(&workspace_id, &block_id, cell.clone());

    let deadline = Instant::now() + Duration::from_secs(3);
    let delivered = loop {
        if let Some(v) = cell.lock().unwrap().take() {
            break v;
        }
        if Instant::now() > deadline {
            panic!("Stow dispatch did not deliver within 3s");
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    delivered.expect("Stow tag-edge POST succeeded against the real backend (2xx)");
    println!(
        "PASS: Stow tagged block {block_id} into the stash hub via real SurrealDB-backed POST /loom/edges"
    );
}
