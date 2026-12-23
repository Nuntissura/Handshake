//! WP-1 live orchestration debug console — HEADLESS SSE proof.
//!
//! Proves account-scoped replay/live SSE ordering through the real console router
//! on a quiet loopback listener with isolated in-memory broadcast hubs.

mod account_session_support;
mod large_stack_support;
mod surreal_test_store_support;
#[allow(dead_code)]
mod user_manual_support;

use std::sync::Arc;
use std::time::Duration;

use account_session_support::{
    NativeBindingEnv, CHANNEL_BINDING_TOKEN_HEADER, NATIVE_BINDING_ENV_LOCK, SESSION_TOKEN_HEADER,
};

use handshake_core::api;
use handshake_core::api::account_scope::ProductLocalResourceScope;
use handshake_core::console_stream::{
    ConsoleBroadcast, ConsoleCategory, ConsoleEntry, ConsoleEntryDraft, ConsoleSeverity,
};
use handshake_core::storage::surreal::SurrealDatabase;
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, WorkspaceScopeRef,
};
use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneFixture;
use handshake_core::AccountBootstrapState;
use large_stack_support::{run_on_large_stack, Flavor};
use surreal_test_store_support::IsolatedSurrealTestStore;
use user_manual_support::start_server;

/// A store of its own with a live native binding, on which accounts sign in for real.
struct ConsoleAccounts {
    store: IsolatedSurrealTestStore,
    binding: NativeBindingEnv,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

/// One signed-in session and the workspace scope the console is mounted for.
#[derive(Clone)]
struct ConsoleReader {
    authority: AccountBootstrapState,
    headers: reqwest::header::HeaderMap,
    exact: ExactResourceScopeAttribution,
}

impl ConsoleAccounts {
    async fn open() -> Self {
        let lock = NATIVE_BINDING_ENV_LOCK.lock().await;
        let binding = NativeBindingEnv::install();
        let store = IsolatedSurrealTestStore::create().await.expect("own console store");
        Self { store, binding, _lock: lock }
    }

    async fn sign_in(&self, label: &str) -> ConsoleReader {
        let account = AuthenticatedModelLaneFixture::create_with_channel_binding(
            self.store.storage(), label, &[], Some(&sha256_hex(self.binding.token())),
        )
        .await
        .expect("signed-in console account with a workspace");
        ConsoleReader {
            authority: AccountBootstrapState::new(
                Arc::new(SurrealDatabase::new(account.storage.clone())),
                account.storage.clone(),
                account.capabilities.clone(),
            ),
            headers: session_headers(&account.identity.session_token, self.binding.token()),
            exact: account.identity.exact.clone(),
        }
    }

    async fn close(mut self) {
        self.store.cleanup().await.expect("remove the console store");
    }
}

fn sha256_hex(value: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn session_headers(session_token: &str, channel_token: &str) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(SESSION_TOKEN_HEADER, session_token.parse().expect("header value"));
    headers.insert(CHANNEL_BINDING_TOKEN_HEADER, channel_token.parse().expect("header value"));
    headers
}

/// Read SSE `data:` lines from the response, deserialize each into a
/// [`ConsoleEntry`], keep those whose subject carries `marker`, and return once
/// `want` matching entries are collected or the deadline elapses.
async fn collect_marked_entries(
    resp: reqwest::Response,
    marker: &str,
    want: usize,
    overall_timeout: Duration,
) -> Vec<ConsoleEntry> {
    let mut resp = resp;
    let mut buf = String::new();
    let mut collected: Vec<ConsoleEntry> = Vec::new();
    let deadline = tokio::time::Instant::now() + overall_timeout;

    while collected.len() < want && tokio::time::Instant::now() < deadline {
        let chunk = match tokio::time::timeout(Duration::from_secs(3), resp.chunk()).await {
            Ok(Ok(Some(bytes))) => bytes,
            Ok(Ok(None)) => break, // stream ended
            Ok(Err(err)) => panic!("SSE read error: {err}"),
            Err(_) => continue, // per-read timeout; re-check deadline
        };
        buf.push_str(&String::from_utf8_lossy(&chunk));

        // SSE events are separated by a blank line.
        while let Some(idx) = buf.find("\n\n") {
            let raw: String = buf[..idx].to_string();
            buf.drain(..idx + 2);
            for line in raw.lines() {
                let Some(data) = line.strip_prefix("data:") else {
                    continue; // event:/id:/comment/keep-alive lines
                };
                let data = data.trim();
                if let Ok(entry) = serde_json::from_str::<ConsoleEntry>(data) {
                    if entry.subject.contains(marker) {
                        collected.push(entry);
                    }
                }
            }
        }
    }
    collected
}

/// Collect the SSE `id:` and decoded payload together so privacy tests prove
/// both externally visible sequence surfaces are account-local.
async fn collect_marked_frames(
    mut response: reqwest::Response,
    marker: &str,
    want: usize,
    overall_timeout: Duration,
) -> Vec<(String, ConsoleEntry)> {
    let mut buf = String::new();
    let mut collected = Vec::new();
    let deadline = tokio::time::Instant::now() + overall_timeout;

    while collected.len() < want && tokio::time::Instant::now() < deadline {
        let chunk = match tokio::time::timeout(Duration::from_millis(250), response.chunk()).await {
            Ok(Ok(Some(bytes))) => bytes,
            Ok(Ok(None)) => break,
            Ok(Err(error)) => panic!("SSE read error: {error}"),
            Err(_) => continue,
        };
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(index) = buf.find("\n\n") {
            let raw = buf[..index].to_owned();
            buf.drain(..index + 2);
            let id = raw
                .lines()
                .find_map(|line| line.strip_prefix("id:").map(str::trim))
                .map(str::to_owned);
            let entry = raw.lines().find_map(|line| {
                line.strip_prefix("data:")
                    .and_then(|data| serde_json::from_str::<ConsoleEntry>(data.trim()).ok())
            });
            if let (Some(id), Some(entry)) = (id, entry) {
                if entry.subject.contains(marker) {
                    collected.push((id, entry));
                }
            }
        }
    }
    collected
}

fn exact_scope(owner: OwnerAccountId, workspace: &str) -> ExactResourceScopeAttribution {
    ExactResourceScopeAttribution {
        owner_account_id: owner,
        actor_principal_id: ActorPrincipalId::mint(),
        authenticated_session_id: AuthenticatedSessionRef::mint(),
        access_space_id: AccessSpaceRef::mint(),
        workspace_id: WorkspaceScopeRef::new(workspace).expect("valid test workspace"),
    }
}

async fn collect_stream_text(mut response: reqwest::Response, duration: Duration) -> String {
    let deadline = tokio::time::Instant::now() + duration;
    let mut body = String::new();
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(250), response.chunk()).await {
            Ok(Ok(Some(bytes))) => body.push_str(&String::from_utf8_lossy(&bytes)),
            Ok(Ok(None)) => break,
            Ok(Err(error)) => panic!("SSE read error: {error}"),
            Err(_) => {}
        }
    }
    body
}

fn scoped_console_draft(
    subject: impl Into<String>,
    scope: ExactResourceScopeAttribution,
) -> ConsoleEntryDraft {
    ConsoleEntryDraft::new(
        ConsoleSeverity::Info,
        ConsoleCategory::System,
        subject,
        "scope privacy regression probe",
        None,
    )
    .with_resource_scope(scope)
}

async fn connect_isolated_console(hub: ConsoleBroadcast, reader: ConsoleReader) -> reqwest::Response {
    let owner = reader.exact.owner_account_id;
    let workspace = reader.exact.workspace_id.as_str().to_owned();
    let server_scope = ProductLocalResourceScope::from_exact(reader.exact)
        .expect("valid server-owned console scope");
    let (base, _server) = start_server(
        api::console_stream::routes(hub, reader.authority).layer(axum::Extension(server_scope)),
    )
    .await;
    let response = reqwest::Client::new()
        .get(format!("{base}/wp1/diagnostics/console/stream"))
        .header("accept", "text/event-stream")
        .header("x-handshake-owner-account", owner.to_string())
        .header("x-handshake-workspace", &workspace)
        .headers(reader.headers)
        .send()
        .await
        .expect("connect isolated console SSE reader");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    response
}

#[test]
fn wp1_console_replay_hides_foreign_and_unattributed_entries_published_before_connect() {
    run_on_large_stack(
        "wp1_console_replay_hides_foreign_and_unattributed_entries_published_before_connect",
        Flavor::CurrentThread,
        wp1_console_replay_hides_foreign_and_unattributed_entries_published_before_connect_body,
    );
}

async fn wp1_console_replay_hides_foreign_and_unattributed_entries_published_before_connect_body() {
    let hub = ConsoleBroadcast::new(8, 8);
    let foreign_owner = OwnerAccountId::mint();
    let accounts = ConsoleAccounts::open().await;
    let reader = accounts.sign_in("console-replay-private").await;
    let owner_scope = reader.exact.clone();
    let foreign_scope = exact_scope(foreign_owner, owner_scope.workspace_id.as_str());
    let owner_marker = format!("owner-replay-{}", uuid::Uuid::now_v7());
    let foreign_marker = format!("foreign-replay-{}", uuid::Uuid::now_v7());
    let unattributed_marker = format!("unattributed-replay-{}", uuid::Uuid::now_v7());

    hub.publish(scoped_console_draft(&owner_marker, owner_scope.clone()));
    hub.publish(scoped_console_draft(&foreign_marker, foreign_scope));
    hub.publish(ConsoleEntryDraft::new(
        ConsoleSeverity::Info,
        ConsoleCategory::System,
        &unattributed_marker,
        "must remain system-only",
        None,
    ));

    let response = connect_isolated_console(hub, reader).await;
    let body = collect_stream_text(response, Duration::from_secs(1)).await;
    assert!(body.contains(&owner_marker), "owner replay row was lost");
    assert!(
        !body.contains(&foreign_marker),
        "foreign replay identifier leaked"
    );
    assert!(
        !body.contains(&unattributed_marker),
        "unattributed replay identifier leaked"
    );
    accounts.close().await;
}

#[test]
fn wp1_console_live_rejects_unattributed_entries_and_recovers_to_owner_entry() {
    run_on_large_stack(
        "wp1_console_live_rejects_unattributed_entries_and_recovers_to_owner_entry",
        Flavor::CurrentThread,
        wp1_console_live_rejects_unattributed_entries_and_recovers_to_owner_entry_body,
    );
}

async fn wp1_console_live_rejects_unattributed_entries_and_recovers_to_owner_entry_body() {
    let hub = ConsoleBroadcast::new(8, 8);
    let accounts = ConsoleAccounts::open().await;
    let reader = accounts.sign_in("console-live-private").await;
    let owner_scope = reader.exact.clone();
    let unattributed_marker = format!("unattributed-live-{}", uuid::Uuid::now_v7());
    let owner_marker = format!("owner-live-{}", uuid::Uuid::now_v7());
    let response = connect_isolated_console(hub.clone(), reader).await;

    hub.publish(ConsoleEntryDraft::new(
        ConsoleSeverity::Info,
        ConsoleCategory::System,
        &unattributed_marker,
        "must remain system-only",
        None,
    ));
    hub.publish(scoped_console_draft(&owner_marker, owner_scope));

    let body = collect_stream_text(response, Duration::from_secs(5)).await;
    assert!(body.contains(&owner_marker), "owner live row was lost");
    assert!(
        !body.contains(&unattributed_marker),
        "unattributed live identifier leaked"
    );
    accounts.close().await;
}

#[test]
fn wp1_console_tiny_buffer_suppresses_foreign_lag_metadata_then_recovers_owner() {
    run_on_large_stack(
        "wp1_console_tiny_buffer_suppresses_foreign_lag_metadata_then_recovers_owner",
        Flavor::CurrentThread,
        wp1_console_tiny_buffer_suppresses_foreign_lag_metadata_then_recovers_owner_body,
    );
}

async fn wp1_console_tiny_buffer_suppresses_foreign_lag_metadata_then_recovers_owner_body() {
    let hub = ConsoleBroadcast::new(1, 1);
    let foreign_owner = OwnerAccountId::mint();
    let accounts = ConsoleAccounts::open().await;
    let reader = accounts.sign_in("console-lag-private").await;
    let owner_scope = reader.exact.clone();
    let foreign_scope = exact_scope(foreign_owner, owner_scope.workspace_id.as_str());
    let foreign_marker = format!("foreign-lag-{}", uuid::Uuid::now_v7());
    let owner_marker = format!("owner-after-lag-{}", uuid::Uuid::now_v7());
    let response = connect_isolated_console(hub.clone(), reader).await;

    // A current-thread runtime and a capacity-one ring make the subscribed
    // receiver fall behind deterministically while this synchronous burst owns
    // the executor. The latest owner row must still be delivered after the
    // Lagged notice is consumed internally.
    for index in 0..64 {
        hub.publish(scoped_console_draft(
            format!("{foreign_marker}-{index}"),
            foreign_scope.clone(),
        ));
    }
    hub.publish(scoped_console_draft(&owner_marker, owner_scope));

    let body = collect_stream_text(response, Duration::from_secs(5)).await;
    assert!(
        body.contains(&owner_marker),
        "the owner stream did not recover after a foreign-only lag burst"
    );
    assert!(
        !body.contains(&foreign_marker),
        "foreign identifiers leaked through the lag path"
    );
    assert!(
        !body.contains("console_lagged") && !body.contains("skipped"),
        "foreign traffic volume leaked through lag metadata"
    );
    accounts.close().await;
}

#[test]
fn wp1_console_replay_live_boundary_is_strictly_ordered_without_duplicates() {
    run_on_large_stack(
        "wp1_console_replay_live_boundary_is_strictly_ordered_without_duplicates",
        Flavor::CurrentThread,
        wp1_console_replay_live_boundary_is_strictly_ordered_without_duplicates_body,
    );
}

async fn wp1_console_replay_live_boundary_is_strictly_ordered_without_duplicates_body() {
    let hub = ConsoleBroadcast::new(8, 8);
    let accounts = ConsoleAccounts::open().await;
    let reader = accounts.sign_in("console-boundary").await;
    let owner_scope = reader.exact.clone();
    let marker = format!("boundary-{}", uuid::Uuid::now_v7());

    hub.publish(scoped_console_draft(
        format!("{marker}-replay-1"),
        owner_scope.clone(),
    ));
    hub.publish(scoped_console_draft(
        format!("{marker}-replay-2"),
        owner_scope.clone(),
    ));
    let response = connect_isolated_console(hub.clone(), reader).await;
    hub.publish(scoped_console_draft(
        format!("{marker}-live-1"),
        owner_scope.clone(),
    ));
    hub.publish(scoped_console_draft(
        format!("{marker}-live-2"),
        owner_scope,
    ));

    let entries = collect_marked_entries(response, &marker, 4, Duration::from_secs(10)).await;
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.subject.as_str())
            .collect::<Vec<_>>(),
        vec![
            format!("{marker}-replay-1"),
            format!("{marker}-replay-2"),
            format!("{marker}-live-1"),
            format!("{marker}-live-2"),
        ]
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>(),
        "replay must finish before the live tail and the boundary must not duplicate rows"
    );
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.seq)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        4,
        "every replay/live row must appear exactly once"
    );
    assert!(
        entries.windows(2).all(|pair| pair[0].seq < pair[1].seq),
        "replay/live sequence ids must remain strictly increasing: {entries:?}"
    );
    accounts.close().await;
}

#[test]
fn wp1_console_forced_subscribe_replay_overlap_is_emitted_once() {
    run_on_large_stack(
        "wp1_console_forced_subscribe_replay_overlap_is_emitted_once",
        Flavor::MultiThread { worker_threads: 2 },
        wp1_console_forced_subscribe_replay_overlap_is_emitted_once_body,
    );
}

async fn wp1_console_forced_subscribe_replay_overlap_is_emitted_once_body() {
    let hub = ConsoleBroadcast::new(8, 8);
    let accounts = ConsoleAccounts::open().await;
    let reader = accounts.sign_in("console-forced-overlap").await;
    let owner_scope = reader.exact.clone();
    let marker = format!("forced-overlap-{}", uuid::Uuid::now_v7());
    let gate = hub.arm_recent_snapshot_gate_for_tests();

    let connecting_hub = hub.clone();
    let connect = tokio::spawn(async move { connect_isolated_console(connecting_hub, reader).await });
    let waiting_gate = gate.clone();
    tokio::task::spawn_blocking(move || waiting_gate.wait_until_blocked())
        .await
        .expect("wait for subscribe/replay boundary");

    let publishing_hub = hub.clone();
    let published_marker = marker.clone();
    let publisher = tokio::task::spawn_blocking(move || {
        publishing_hub.publish(scoped_console_draft(&published_marker, owner_scope))
    });
    gate.release();
    let response = connect.await.expect("console connection task");
    publisher.await.expect("boundary publisher");
    let entries = collect_marked_entries(response, &marker, 2, Duration::from_secs(5)).await;
    assert_eq!(
        entries.len(),
        1,
        "an entry present in both the replay snapshot and subscribed live ring must be emitted once: {entries:?}"
    );
    accounts.close().await;
}

#[test]
fn wp1_console_atomic_snapshot_preserves_owner_order_across_foreign_eviction_burst() {
    run_on_large_stack(
        "wp1_console_atomic_snapshot_preserves_owner_order_across_foreign_eviction_burst",
        Flavor::MultiThread { worker_threads: 2 },
        wp1_console_atomic_snapshot_preserves_owner_order_across_foreign_eviction_burst_body,
    );
}

async fn wp1_console_atomic_snapshot_preserves_owner_order_across_foreign_eviction_burst_body() {
    let hub = ConsoleBroadcast::new(64, 2);
    let foreign = OwnerAccountId::mint();
    let accounts = ConsoleAccounts::open().await;
    let reader = accounts.sign_in("console-eviction-window").await;
    let owner_scope = reader.exact.clone();
    let foreign_scope = exact_scope(foreign, owner_scope.workspace_id.as_str());
    let owner_marker = format!("ordered-owner-{}", uuid::Uuid::now_v7());
    let owner_first = format!("{owner_marker}-first");
    let owner_second = format!("{owner_marker}-second");
    let foreign_marker = format!("evicting-foreign-{}", uuid::Uuid::now_v7());
    let gate = hub.arm_recent_snapshot_gate_for_tests();

    let connecting_hub = hub.clone();
    let connect = tokio::spawn(async move { connect_isolated_console(connecting_hub, reader).await });
    let waiting_gate = gate.clone();
    tokio::task::spawn_blocking(move || waiting_gate.wait_until_blocked())
        .await
        .expect("wait for subscribe/replay boundary");

    // Queue the exact historical failure interleaving while the route holds the
    // publication mutex: owner E1, a foreign eviction burst, then owner E2.
    let publishing_hub = hub.clone();
    let published_foreign_marker = foreign_marker.clone();
    let publisher = tokio::task::spawn_blocking(move || {
        publishing_hub.publish(scoped_console_draft(&owner_first, owner_scope.clone()));
        for index in 0..8 {
            publishing_hub.publish(scoped_console_draft(
                format!("{published_foreign_marker}-{index}"),
                foreign_scope.clone(),
            ));
        }
        publishing_hub.publish(scoped_console_draft(&owner_second, owner_scope));
    });
    gate.release();

    let response = connect.await.expect("console connection task");
    publisher.await.expect("ordered boundary publisher");
    let body = collect_stream_text(response, Duration::from_secs(5)).await;
    let owner_frames = body
        .split("\n\n")
        .filter_map(|frame| {
            let id = frame
                .lines()
                .find_map(|line| line.strip_prefix("id:").map(str::trim))?;
            let entry = frame.lines().find_map(|line| {
                line.strip_prefix("data:")
                    .and_then(|data| serde_json::from_str::<ConsoleEntry>(data.trim()).ok())
            })?;
            entry
                .subject
                .contains(&owner_marker)
                .then(|| (id.to_owned(), entry))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        owner_frames.len(),
        2,
        "both owner events must arrive: {body}"
    );
    assert_eq!(
        owner_frames
            .iter()
            .map(|(_, entry)| entry.subject.as_str())
            .collect::<Vec<_>>(),
        vec![
            format!("{owner_marker}-first"),
            format!("{owner_marker}-second")
        ]
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>(),
        "atomic snapshot/live handoff must preserve publication order"
    );
    assert_eq!(
        owner_frames
            .iter()
            .map(|(id, entry)| (id.as_str(), entry.seq))
            .collect::<Vec<_>>(),
        vec![("0", 0), ("1", 1)]
    );
    assert!(
        !body.contains(&foreign_marker),
        "foreign replay/live rows must not leak: {body}"
    );
    assert!(
        !body.contains("console_lagged") && !body.contains("skipped"),
        "foreign traffic must not expose lag metadata: {body}"
    );
    accounts.close().await;
}

#[test]
fn wp1_console_visible_ids_are_contiguous_across_foreign_bursts() {
    run_on_large_stack(
        "wp1_console_visible_ids_are_contiguous_across_foreign_bursts",
        Flavor::CurrentThread,
        wp1_console_visible_ids_are_contiguous_across_foreign_bursts_body,
    );
}

async fn wp1_console_visible_ids_are_contiguous_across_foreign_bursts_body() {
    let hub = ConsoleBroadcast::new(64, 64);
    let foreign = OwnerAccountId::mint();
    let accounts = ConsoleAccounts::open().await;
    let reader = accounts.sign_in("console-contiguous").await;
    let owner_scope = reader.exact.clone();
    let foreign_scope = exact_scope(foreign, owner_scope.workspace_id.as_str());
    let marker = format!("visible-owner-{}", uuid::Uuid::now_v7());
    let response = connect_isolated_console(hub.clone(), reader).await;

    hub.publish(scoped_console_draft(
        format!("{marker}-first"),
        owner_scope.clone(),
    ));
    for index in 0..32 {
        hub.publish(scoped_console_draft(
            format!("hidden-foreign-{marker}-{index}"),
            foreign_scope.clone(),
        ));
    }
    hub.publish(scoped_console_draft(
        format!("{marker}-second"),
        owner_scope,
    ));

    let frames = collect_marked_frames(response, &marker, 2, Duration::from_secs(10)).await;
    assert_eq!(frames.len(), 2, "both authorized entries must arrive");
    assert_eq!(
        frames.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
        vec!["0", "1"],
        "SSE ids must not reveal the count of filtered foreign entries"
    );
    assert_eq!(
        frames
            .iter()
            .map(|(_, entry)| entry.seq)
            .collect::<Vec<_>>(),
        vec![0, 1],
        "payload sequence ids must be contiguous inside the authorized stream"
    );
    accounts.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wp1_console_concurrent_publishers_keep_history_and_live_order_identical() {
    const PUBLISHERS: usize = 256;
    let hub = ConsoleBroadcast::new(PUBLISHERS * 2, PUBLISHERS * 2);
    let mut live = hub.subscribe();
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(PUBLISHERS));
    let mut tasks = Vec::with_capacity(PUBLISHERS);
    for index in 0..PUBLISHERS {
        let publisher = hub.clone();
        let start = barrier.clone();
        tasks.push(tokio::spawn(async move {
            start.wait().await;
            publisher.publish_parts(
                ConsoleSeverity::Info,
                ConsoleCategory::System,
                format!("concurrent-{index}"),
                "concurrent ordering proof",
                None,
            )
        }));
    }
    let mut returned = Vec::with_capacity(PUBLISHERS);
    for task in tasks {
        returned.push(task.await.expect("concurrent publisher task"));
    }
    let history = hub.recent(PUBLISHERS);
    let mut received = Vec::with_capacity(PUBLISHERS);
    for _ in 0..PUBLISHERS {
        received.push(live.recv().await.expect("concurrent live entry"));
    }

    assert_eq!(
        received, history,
        "history and live subscribers must observe the same serialized publish order"
    );
    assert_eq!(
        history.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
        (0..PUBLISHERS as u64).collect::<Vec<_>>(),
        "serialized publication must preserve contiguous sequence order"
    );
    let returned_by_seq = returned
        .into_iter()
        .map(|entry| (entry.seq, entry.subject))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(
        returned_by_seq.len(),
        PUBLISHERS,
        "each concurrent publisher receives one unique sequence"
    );
}
