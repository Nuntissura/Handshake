//! WP-1 console SSE exact-scope/privacy proof with no relational fixture path.

mod account_session_support;
mod large_stack_support;
mod surreal_test_store_support;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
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

#[test]
fn console_replay_hides_every_foreign_scope_dimension_and_unattributed_rows() {
    run_on_large_stack(
        "console_replay_hides_every_foreign_scope_dimension_and_unattributed_rows",
        Flavor::CurrentThread,
        console_replay_hides_every_foreign_scope_dimension_and_unattributed_rows_body,
    );
}

async fn console_replay_hides_every_foreign_scope_dimension_and_unattributed_rows_body() {
    let accounts = ConsoleAccounts::open().await;
    let reader = accounts.sign_in("console-owner").await;
    let hub = ConsoleBroadcast::new(32, 32);
    let owner = reader.exact.clone();
    let owner_marker = "owner-console-secret";
    hub.publish(scoped_draft(owner_marker, owner.clone()));
    let mut foreign_markers = Vec::new();
    for (index, foreign) in one_field_mismatches(&owner).into_iter().enumerate() {
        let marker = format!("foreign-console-secret-{index}");
        hub.publish(scoped_draft(&marker, foreign));
        foreign_markers.push(marker);
    }
    let unattributed = "unattributed-console-secret";
    hub.publish(ConsoleEntryDraft::new(
        ConsoleSeverity::Info,
        ConsoleCategory::System,
        unattributed,
        "must remain system-only",
        None,
    ));

    let response = connect(hub, &reader).await;
    let body = collect_stream_text(response, Duration::from_secs(1)).await;
    assert!(body.contains(owner_marker));
    assert!(!body.contains(unattributed));
    for marker in foreign_markers {
        assert!(!body.contains(&marker), "foreign identifier leaked: {body}");
    }
    drop(reader);
    accounts.close().await;
}

#[test]
fn console_visible_sse_ids_are_contiguous_across_filtered_foreign_bursts() {
    run_on_large_stack(
        "console_visible_sse_ids_are_contiguous_across_filtered_foreign_bursts",
        Flavor::CurrentThread,
        console_visible_sse_ids_are_contiguous_across_filtered_foreign_bursts_body,
    );
}

async fn console_visible_sse_ids_are_contiguous_across_filtered_foreign_bursts_body() {
    let accounts = ConsoleAccounts::open().await;
    let reader = accounts.sign_in("console-contiguous").await;
    let hub = ConsoleBroadcast::new(64, 64);
    let owner = reader.exact.clone();
    let foreign = one_field_mismatches(&owner)
        .into_iter()
        .next()
        .expect("foreign scope");
    let marker = "visible-owner-console";
    let response = connect(hub.clone(), &reader).await;
    hub.publish(scoped_draft(format!("{marker}-first"), owner.clone()));
    for index in 0..32 {
        hub.publish(scoped_draft(
            format!("hidden-foreign-{marker}-{index}"),
            foreign.clone(),
        ));
    }
    hub.publish(scoped_draft(format!("{marker}-second"), owner));

    let frames = collect_marked_frames(response, marker, 2, Duration::from_secs(10)).await;
    assert_eq!(frames.len(), 2);
    assert_eq!(
        frames.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
        vec!["0", "1"]
    );
    assert_eq!(
        frames
            .iter()
            .map(|(_, entry)| entry.seq)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
    drop(reader);
    accounts.close().await;
}

async fn connect(hub: ConsoleBroadcast, reader: &ConsoleReader) -> reqwest::Response {
    let mounted =
        ProductLocalResourceScope::from_exact(reader.exact.clone()).expect("exact console scope");
    let app = api::console_stream::routes(hub, reader.authority.clone())
        .layer(axum::Extension(mounted));
    let (base, _server) = serve(app).await;
    open_stream(&base, reader).await
}

async fn serve(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind quiet loopback listener");
    let address = listener.local_addr().expect("loopback address");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve console SSE");
    });
    (format!("http://{address}"), server)
}

async fn open_stream(base: &str, reader: &ConsoleReader) -> reqwest::Response {
    let response = reqwest::Client::new()
        .get(format!("{base}/wp1/diagnostics/console/stream"))
        .header("accept", "text/event-stream")
        .headers(reader.headers.clone())
        .send()
        .await
        .expect("connect console SSE");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    response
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

async fn collect_marked_frames(
    mut response: reqwest::Response,
    marker: &str,
    want: usize,
    timeout: Duration,
) -> Vec<(String, ConsoleEntry)> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buffer = String::new();
    let mut frames = Vec::new();
    while frames.len() < want && tokio::time::Instant::now() < deadline {
        let chunk = match tokio::time::timeout(Duration::from_millis(250), response.chunk()).await {
            Ok(Ok(Some(bytes))) => bytes,
            Ok(Ok(None)) => break,
            Ok(Err(error)) => panic!("SSE read error: {error}"),
            Err(_) => continue,
        };
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(index) = buffer.find("\n\n") {
            let raw = buffer[..index].to_owned();
            buffer.drain(..index + 2);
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
                    frames.push((id, entry));
                }
            }
        }
    }
    frames
}

fn scoped_draft(
    subject: impl Into<String>,
    scope: ExactResourceScopeAttribution,
) -> ConsoleEntryDraft {
    ConsoleEntryDraft::new(
        ConsoleSeverity::Info,
        ConsoleCategory::System,
        subject,
        "scope privacy proof",
        None,
    )
    .with_resource_scope(scope)
}

fn one_field_mismatches(
    exact: &ExactResourceScopeAttribution,
) -> Vec<ExactResourceScopeAttribution> {
    let mut owner = exact.clone();
    owner.owner_account_id = OwnerAccountId::mint();
    let mut actor = exact.clone();
    actor.actor_principal_id = ActorPrincipalId::mint();
    let mut session = exact.clone();
    session.authenticated_session_id = AuthenticatedSessionRef::mint();
    let mut access = exact.clone();
    access.access_space_id = AccessSpaceRef::mint();
    let mut workspace = exact.clone();
    workspace.workspace_id =
        WorkspaceScopeRef::new("workspace-console-foreign").expect("workspace");
    vec![owner, actor, session, access, workspace]
}

// ---------------------------------------------------------------------------
// MT-172: an open stream ends with its session or its mount
// ---------------------------------------------------------------------------

/// The stated bound for logout, revocation and unmount is 1 s, idle or not. The rest is slack.
const ENDS_SOON: Duration = Duration::from_secs(3);

/// The stated bound for expiry on an idle stream is 6 s, plus one session read. The rest is slack.
const ENDS_AFTER_EXPIRY: Duration = Duration::from_secs(12);

/// The product router for one signed-in session, on the shared console hub it serves in production.
struct MountedConsole {
    base: String,
    runtime: api::ApiRouteRuntime,
    server: tokio::task::JoinHandle<()>,
}

impl MountedConsole {
    async fn mount(accounts: &ConsoleAccounts, reader: &ConsoleReader) -> Self {
        use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
        use handshake_core::process_ledger::{
            production_process_sandbox_registry, ProcessReclaimRuntime, ReclaimResourceScope,
        };
        use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};

        let storage = reader.authority.surreal.clone();
        let recorder = Arc::new(SurrealFlightRecorder::new(storage.clone(), 7).expect("own test recorder"));
        let process = ProcessReclaimRuntime::production(
            storage.clone(),
            ReclaimResourceScope::from_exact(&reader.exact).expect("reclaim scope"),
            None,
            production_process_sandbox_registry(),
            format!("console:{}:{}", accounts.store.namespace(), reader.exact.authenticated_session_id),
            Duration::from_secs(30),
        )
        .await
        .expect("retained process runtime");
        let state = handshake_core::AppState {
            storage: reader.authority.storage.clone(),
            surreal: storage,
            flight_recorder: recorder.clone(),
            diagnostics: recorder,
            llm_client: Arc::new(handshake_core::llm::InMemoryLlmClient::new("unused".into())),
            capability_registry: reader.authority.capability_registry.clone(),
            session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
        };
        let api::ApiRoutes { router, runtime } = api::routes_with_process_reclaim_runtime(
            state,
            process,
            ProductLocalResourceScope::from_exact(reader.exact.clone()).expect("exact console scope"),
            api::model_access::ModelAccessState::production(),
        );
        let (base, server) = serve(router).await;
        Self { base, runtime, server }
    }

    async fn retire(self) {
        self.server.abort();
        let _ = self.server.await;
        let report = self.runtime.drain_and_join(Duration::from_secs(30)).await;
        assert!(report.process_reclaim_quiesced, "{report:?}");
    }
}

#[derive(Clone, Copy, Debug)]
enum Ending {
    Logout,
    Revocation,
    GrantWithdrawal,
    Unmount,
}

impl Ending {
    async fn happen(self, console: &MountedConsole, reader: &ConsoleReader) {
        match self {
            Self::Logout => {
                let answer = reqwest::Client::new()
                    .post(format!("{}/authority/logout", console.base))
                    .headers(reader.headers.clone())
                    .send()
                    .await
                    .expect("send the logout");
                assert_eq!(answer.status(), reqwest::StatusCode::OK);
            }
            Self::Revocation => reader
                .authority
                .surreal
                .revoke_session(&reader.exact.authenticated_session_id.to_string())
                .await
                .expect("revoke the session"),
            Self::GrantWithdrawal => {
                let grant = console_grant(reader).await;
                reader.authority.surreal.revoke_grant(&grant).await.expect("withdraw the workspace grant");
            }
            Self::Unmount => console.runtime.end_open_streams(),
        }
    }
}

/// The grant that admits this session to the console.
async fn console_grant(reader: &ConsoleReader) -> String {
    use handshake_core::storage::surreal::resource_authority::{
        AuthorizationRequest, ResourceAction, ResourceKind,
    };
    let header = |name: &str| reader.headers[name].to_str().expect("header text").to_owned();
    reader
        .authority
        .surreal
        .authorize_protected_resource(AuthorizationRequest {
            session_token: header(SESSION_TOKEN_HEADER),
            channel_binding_hash: Some(sha256_hex(&header(CHANNEL_BINDING_TOKEN_HEADER))),
            capability_id: "fs.read".to_owned(),
            resource_kind: ResourceKind::Workspace,
            external_resource_id: reader.exact.workspace_id.as_str().to_owned(),
            action: ResourceAction::Read,
        })
        .await
        .expect("the mounted session reads its workspace")
        .grant_id
}

/// The session itself is still good and only the grant is gone.
async fn assert_only_the_grant_is_gone(console: &MountedConsole, reader: &ConsoleReader) {
    for (path, expected) in [
        ("/authority/session", reqwest::StatusCode::OK),
        ("/wp1/diagnostics/console/stream", reqwest::StatusCode::FORBIDDEN),
    ] {
        let answer = reqwest::Client::new()
            .get(format!("{}{path}", console.base))
            .headers(reader.headers.clone())
            .send()
            .await
            .expect("ask with the same session");
        assert_eq!(answer.status(), expected, "{path}");
    }
}

/// On the mounted product: once while nothing is published, and once under steady traffic of the
/// same owner, of which nothing published after the ending may arrive.
async fn open_streams_end_after(ending: Ending) {
    let accounts = ConsoleAccounts::open().await;
    for traffic in [false, true] {
        let case = format!("{ending:?}-{traffic}");
        let reader = accounts.sign_in("console-end").await;
        let console = MountedConsole::mount(&accounts, &reader).await;
        let mut stream = open_stream(&console.base, &reader).await;
        ConsoleBroadcast::shared().publish(scoped_draft("live-row", reader.exact.clone()));
        read_until(&mut stream, "live-row").await;

        let ended = Arc::new(AtomicBool::new(false));
        let publisher = traffic.then(|| {
            let (ended, exact) = (ended.clone(), reader.exact.clone());
            tokio::spawn(async move {
                loop {
                    let subject = if ended.load(Ordering::SeqCst) { "row-after-the-end" } else { "live-row" };
                    ConsoleBroadcast::shared().publish(scoped_draft(subject, exact.clone()));
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
        });
        ending.happen(&console, &reader).await;
        ended.store(true, Ordering::SeqCst);

        let rest = read_to_end(stream, ENDS_SOON).await;
        if let Some(publisher) = publisher {
            publisher.abort();
        }
        let rest = rest.unwrap_or_else(|| panic!("{case}: the stream is still open"));
        assert!(!rest.contains("row-after-the-end"), "{case}: a later row arrived: {rest}");
        if matches!(ending, Ending::GrantWithdrawal) {
            assert_only_the_grant_is_gone(&console, &reader).await;
        }
        console.retire().await;
    }
    accounts.close().await;
}

#[test]
fn console_stream_ends_after_logout() {
    run_on_large_stack(
        "console_stream_ends_after_logout",
        Flavor::MultiThread { worker_threads: 2 },
        || open_streams_end_after(Ending::Logout),
    );
}

#[test]
fn console_stream_ends_after_revocation() {
    run_on_large_stack(
        "console_stream_ends_after_revocation",
        Flavor::MultiThread { worker_threads: 2 },
        || open_streams_end_after(Ending::Revocation),
    );
}

#[test]
fn console_stream_ends_after_its_grant_is_withdrawn() {
    run_on_large_stack(
        "console_stream_ends_after_its_grant_is_withdrawn",
        Flavor::MultiThread { worker_threads: 2 },
        || open_streams_end_after(Ending::GrantWithdrawal),
    );
}

#[test]
fn console_stream_ends_with_its_mount() {
    run_on_large_stack(
        "console_stream_ends_with_its_mount",
        Flavor::MultiThread { worker_threads: 2 },
        || open_streams_end_after(Ending::Unmount),
    );
}

#[test]
fn console_stream_ends_when_its_session_expires() {
    run_on_large_stack(
        "console_stream_ends_when_its_session_expires",
        Flavor::MultiThread { worker_threads: 2 },
        console_stream_ends_when_its_session_expires_body,
    );
}

async fn console_stream_ends_when_its_session_expires_body() {
    let accounts = ConsoleAccounts::open().await;
    let storage = accounts.store.storage().clone();
    let account = AuthenticatedModelLaneFixture::create_with_channel_binding(
        &storage, "console-expiry", &[], Some(&sha256_hex(accounts.binding.token())),
    )
    .await
    .expect("signed-in console account with a workspace");
    let key = &account.identity.actor_id;
    let short = storage
        .provision_principal(
            key, key, "human_account", key, "Operator", &["fs.read".to_owned()], key,
            Some(&account.identity.channel_binding_hash), Duration::from_secs(20),
        )
        .await
        .expect("a short session of the same principal")
        .session;
    let mut exact = account.identity.exact.clone();
    exact.authenticated_session_id = AuthenticatedSessionRef::from_uuid(
        uuid::Uuid::parse_str(&short.session_id).expect("session UUID"),
    );
    account.lifecycle.register_active(exact.clone()).expect("mount the short session");
    let reader = ConsoleReader {
        authority: AccountBootstrapState::new(
            Arc::new(SurrealDatabase::new(storage.clone())),
            storage.clone(),
            account.capabilities.clone(),
        ),
        headers: session_headers(&short.token, accounts.binding.token()),
        exact: exact.clone(),
    };

    let (idle_hub, busy_hub) = (ConsoleBroadcast::new(8, 8), ConsoleBroadcast::new(8, 8));
    let mut idle = connect(idle_hub.clone(), &reader).await;
    let mut busy = connect(busy_hub.clone(), &reader).await;
    for (hub, stream) in [(&idle_hub, &mut idle), (&busy_hub, &mut busy)] {
        hub.publish(scoped_draft("live-row", exact.clone()));
        read_until(stream, "live-row").await;
    }
    let left = (short.expires_at - chrono::Utc::now()).to_std().expect("the session is still valid");
    tokio::time::sleep(left + Duration::from_millis(100)).await;
    busy_hub.publish(scoped_draft("row-after-the-end", exact));

    let (idle, busy) =
        tokio::join!(read_to_end(idle, ENDS_AFTER_EXPIRY), read_to_end(busy, ENDS_AFTER_EXPIRY));
    idle.expect("the idle stream is still open");
    let busy = busy.expect("the busy stream is still open");
    assert!(!busy.contains("row-after-the-end"), "a later row arrived: {busy}");

    drop((reader, account, storage));
    accounts.close().await;
}

async fn read_until(response: &mut reqwest::Response, marker: &str) {
    let mut body = String::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !body.contains(marker) {
            let bytes = response.chunk().await.expect("SSE read").expect("the stream is open");
            body.push_str(&String::from_utf8_lossy(&bytes));
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{marker} did not arrive: {body}"));
}

/// The rest of the stream, or `None` when it has not ended within `limit`.
async fn read_to_end(mut response: reqwest::Response, limit: Duration) -> Option<String> {
    tokio::time::timeout(limit, async {
        let mut body = String::new();
        while let Some(bytes) = response.chunk().await.expect("SSE read") {
            body.push_str(&String::from_utf8_lossy(&bytes));
        }
        body
    })
    .await
    .ok()
}
