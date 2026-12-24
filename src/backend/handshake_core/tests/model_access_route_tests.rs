//! MT-015 (F-i): HTTP route tests for the operator cloud-model access surface.
//!
//! Before this MT the `/model-access` handlers hardcoded
//! `CloudModelAccess::production()` (the OS keychain), so the operator-facing
//! BYOK route was structurally untestable and had ZERO tests. The handlers now
//! resolve the service through a `CloudAccessProvider` seam on
//! `ModelAccessState`. These tests inject:
//!
//! * an in-memory-vault-backed provider (a shared `InMemorySecretsVault`), so
//!   the store/enumerate paths are exercised WITHOUT touching the host keychain
//!   and WITHOUT building a full `AppState` or any durable database; and
//! * a provider that always reports the keychain as unavailable, so the
//!   fail-closed 503 path is reachable deterministically.
//!
//! Proven here:
//! * `PUT store` -> 200 and the response body NEVER echoes the key (the key is
//!   written only to the vault and round-trips back out);
//! * `PUT gemini` -> 404 (Gemini is excluded by construction);
//! * `PUT` empty key -> 400;
//! * keychain-unavailable -> 503;
//! * `GET providers` reflects the stored key as `configured`, excludes Gemini,
//!   and never carries key material over HTTP.
//!
//! The OS-keychain leak proof (key stored only in the keychain, never in logs /
//! FR / EventLedger / audit rows) lives in `cloud_byok_access_config_leak_tests`.
//!
//! `cli_login_start_is_one_console_line_for_the_signed_in_owner_only` is the one test here that
//! signs in accounts on an own embedded store: a console line reaches a reader only by its owner.

mod account_session_support;
mod large_stack_support;
mod surreal_test_store_support;

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex, Once, OnceLock, RwLock};
use std::time::Duration;

use account_session_support::{
    NativeBindingEnv, CHANNEL_BINDING_TOKEN_HEADER, NATIVE_BINDING_ENV_LOCK, SESSION_TOKEN_HEADER,
};
use handshake_core::api::account_scope::ProductLocalResourceScope;
use handshake_core::api::model_access::{
    authenticated_routes, routes, CloudAccessProvider, ModelAccessState,
};
use handshake_core::console_stream::{
    ConsoleBroadcast, ConsoleCategory, ConsoleEntry, ConsoleEntryDraft, ConsoleSeverity,
};
use handshake_core::model_runtime::cloud::{
    AccessConfigError, ByokProvider, CliBridgeAuthStatus, CliBridgeAuthStatusProbe,
    CliBridgeLoginLaunchError, CliBridgeLoginLauncher, CliBridgeProvider, CloudModelAccess,
    InMemorySecretsVault, InteractiveLoginTransport, SecretsVault, SecretsVaultError,
};
use handshake_core::storage::surreal::{SurrealDatabase, SurrealStorage};
use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneFixture;
use handshake_core::{AccountBootstrapState, AppState};
use large_stack_support::{run_on_large_stack, Flavor};
use serde_json::Value;
use surreal_test_store_support::IsolatedSurrealTestStore;
use zeroize::Zeroizing;

#[derive(Clone, Default)]
struct SharedTraceBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for SharedTraceBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::Other, "trace lock poisoned"))?
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedTraceBuffer {
    type Writer = SharedTraceBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn capture_tracing() -> SharedTraceBuffer {
    static BUFFER: OnceLock<SharedTraceBuffer> = OnceLock::new();
    static INIT: Once = Once::new();
    let buffer = BUFFER.get_or_init(SharedTraceBuffer::default).clone();
    INIT.call_once(|| {
        tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .try_init()
            .expect("install model-access route tracing capture");
    });
    tracing::info!(
        target: "handshake_core::tests::model_access",
        marker = "model-access-tracing-live",
        "public tracing capture marker"
    );
    buffer
}

struct EchoingFailVault;

impl SecretsVault for EchoingFailVault {
    fn put(&self, _lane: &str, secret: &str) -> Result<(), SecretsVaultError> {
        Err(SecretsVaultError::KeychainBackend(format!(
            "injected backend echoed submitted value {secret}"
        )))
    }

    fn get(&self, lane: &str) -> Result<Zeroizing<String>, SecretsVaultError> {
        Err(SecretsVaultError::NoSecretForLane(lane.to_string()))
    }

    fn delete(&self, _lane: &str) -> Result<(), SecretsVaultError> {
        Ok(())
    }

    fn list_lanes(&self) -> Result<Vec<String>, SecretsVaultError> {
        Ok(Vec::new())
    }
}

struct EchoingFailProvider;

impl CloudAccessProvider for EchoingFailProvider {
    fn access(&self) -> Result<CloudModelAccess, AccessConfigError> {
        Ok(CloudModelAccess::with_vault(
            Arc::new(EchoingFailVault),
            "EchoingFailVault",
        ))
    }
}

/// Provider backed by a shared in-memory vault so a stored key persists across
/// requests within a test. Never touches the host keychain.
struct InMemoryProvider {
    vault: Arc<InMemorySecretsVault>,
}

impl CloudAccessProvider for InMemoryProvider {
    fn access(&self) -> Result<CloudModelAccess, AccessConfigError> {
        Ok(CloudModelAccess::with_vault(
            self.vault.clone(),
            "InMemorySecretsVault",
        ))
    }
}

/// Provider that always fails as if the OS keychain feature were disabled, so
/// the fail-closed 503 path is testable with default features on.
struct KeychainUnavailableProvider;

impl CloudAccessProvider for KeychainUnavailableProvider {
    fn access(&self) -> Result<CloudModelAccess, AccessConfigError> {
        Err(AccessConfigError::KeychainUnavailable)
    }
}

#[derive(Default)]
struct TypedCliAuthProbe {
    statuses: RwLock<BTreeMap<CliBridgeProvider, CliBridgeAuthStatus>>,
    calls: Mutex<Vec<CliBridgeProvider>>,
}

impl TypedCliAuthProbe {
    fn set_all(&self, status: CliBridgeAuthStatus) {
        let mut statuses = self.statuses.write().expect("auth status lock");
        statuses.clear();
        for provider in CliBridgeProvider::OFFERED {
            statuses.insert(provider, status);
        }
    }

    fn calls(&self) -> Vec<CliBridgeProvider> {
        self.calls.lock().expect("auth calls lock").clone()
    }
}

impl CliBridgeAuthStatusProbe for TypedCliAuthProbe {
    fn auth_status(&self, provider: CliBridgeProvider) -> CliBridgeAuthStatus {
        self.calls.lock().expect("auth calls lock").push(provider);
        self.statuses
            .read()
            .expect("auth status lock")
            .get(&provider)
            .copied()
            .unwrap_or(CliBridgeAuthStatus::Unavailable)
    }
}

/// In-memory stand-in for the production PTY login transport.
///
/// The ROUTE contract is what these tests own: session identity, typed status
/// transitions, transcript delivery, and operator input reaching the process.
/// The real ConPTY behaviour (no console window, no foreground change, real
/// identity pinning, real ledger START/STOP) is proven separately by
/// `cli_bridge_login_quiet_tests` against `LiveCliSpawner`, so this stand-in is
/// a transport double, not a substitute for that proof.
#[derive(Debug, Default)]
struct FakeLoginTransport {
    transcript: Mutex<Vec<u8>>,
    written: Mutex<Vec<u8>>,
    exit_code: Mutex<Option<i32>>,
    cancelled: Mutex<bool>,
}

impl InteractiveLoginTransport for FakeLoginTransport {
    fn pid(&self) -> u32 {
        4242
    }

    fn transcript(&self) -> Vec<u8> {
        self.transcript.lock().expect("transcript lock").clone()
    }

    fn write_input(&self, bytes: &[u8]) -> Result<(), String> {
        self.written
            .lock()
            .expect("written lock")
            .extend_from_slice(bytes);
        Ok(())
    }

    fn exit_code(&self) -> Option<i32> {
        *self.exit_code.lock().expect("exit lock")
    }

    fn cancel(&self) {
        *self.cancelled.lock().expect("cancel lock") = true;
    }
}

#[derive(Default)]
struct CapturingCliLoginLauncher {
    calls: Mutex<Vec<CliBridgeProvider>>,
    transports: Mutex<Vec<Arc<FakeLoginTransport>>>,
}

impl CliBridgeLoginLauncher for CapturingCliLoginLauncher {
    fn launch_login(
        &self,
        provider: CliBridgeProvider,
    ) -> Result<Arc<dyn InteractiveLoginTransport>, CliBridgeLoginLaunchError> {
        self.calls.lock().expect("login calls lock").push(provider);
        let transport = Arc::new(FakeLoginTransport::default());
        self.transports
            .lock()
            .expect("transport lock")
            .push(transport.clone());
        Ok(transport as Arc<dyn InteractiveLoginTransport>)
    }
}

impl CapturingCliLoginLauncher {
    fn last_transport(&self) -> Arc<FakeLoginTransport> {
        self.transports
            .lock()
            .expect("transport lock")
            .last()
            .cloned()
            .expect("a login transport was created")
    }
}

fn in_memory_state() -> (ModelAccessState, Arc<InMemorySecretsVault>) {
    let vault = Arc::new(InMemorySecretsVault::default());
    let state = ModelAccessState::with_provider_and_cli_auth_probe(
        Arc::new(InMemoryProvider {
            vault: vault.clone(),
        }),
        Arc::new(TypedCliAuthProbe::default()),
    );
    (state, vault)
}

async fn start_server(state: ModelAccessState) -> (String, tokio::task::JoinHandle<()>) {
    serve(routes(state)).await
}

async fn serve(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("model-access server");
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_login_route_returns_only_backend_owned_launch_handle() {
    let vault = Arc::new(InMemorySecretsVault::default());
    let launcher = Arc::new(CapturingCliLoginLauncher::default());
    let state = ModelAccessState::with_provider_cli_runtime(
        Arc::new(InMemoryProvider { vault }),
        Arc::new(TypedCliAuthProbe::default()),
        launcher.clone(),
    );
    let (base, server) = start_server(state).await;
    let response = reqwest::Client::new()
        .post(format!("{base}/model-access/cli-bridge/codex/login"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("launch login request");
    assert_eq!(response.status().as_u16(), 200);
    let body = response.text().await.expect("login launch body");
    assert!(!body.contains("executable"), "{body}");
    assert!(!body.contains("args"), "{body}");
    assert!(!body.contains("PATH"), "{body}");
    let value: Value = serde_json::from_str(&body).expect("login launch JSON");
    assert_eq!(value["provider"], "codex");
    // The launch receipt is a backend-owned session id. The pid is now kept
    // entirely inside the backend (the process ledger owns it), so the GUI
    // receives strictly less process detail than the previous pid handle did.
    assert!(
        value["session_id"].as_str().is_some_and(|id| !id.is_empty()),
        "{body}"
    );
    assert!(value.get("pid").is_none(), "{body}");
    assert!(!body.contains("4242"), "{body}");
    assert_eq!(value["status"], "pending");
    assert_eq!(
        launcher.calls.lock().expect("login calls lock").as_slice(),
        &[CliBridgeProvider::Codex]
    );
    server.abort();
}

/// The in-app login session is drivable end to end over HTTP: poll returns the
/// provider's transcript and typed status, operator input reaches the login
/// process's stdin, and cancel terminates it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_login_session_is_pollable_typeable_and_cancellable() {
    let vault = Arc::new(InMemorySecretsVault::default());
    let launcher = Arc::new(CapturingCliLoginLauncher::default());
    let state = ModelAccessState::with_provider_cli_runtime(
        Arc::new(InMemoryProvider { vault }),
        Arc::new(TypedCliAuthProbe::default()),
        launcher.clone(),
    );
    let (base, server) = start_server(state).await;
    let client = reqwest::Client::new();

    let start: Value = client
        .post(format!("{base}/model-access/cli-bridge/claude_code/login"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("start login")
        .json()
        .await
        .expect("start login JSON");
    let session_id = start["session_id"].as_str().expect("session id").to_string();
    assert_eq!(start["status"], "pending", "{start}");

    // The provider prints its device-code prompt; the poll route must surface it
    // verbatim (ANSI stripped) so the operator can read it INSIDE Handshake.
    let transport = launcher.last_transport();
    transport
        .transcript
        .lock()
        .expect("transcript lock")
        .extend_from_slice(
            b"\x1b[1mOpen https://example.invalid/device\x1b[0m\r\nEnter code: ",
        );

    let polled: Value = client
        .get(format!("{base}/model-access/cli-bridge-login/{session_id}"))
        .send()
        .await
        .expect("poll login")
        .json()
        .await
        .expect("poll JSON");
    assert_eq!(polled["status"], "awaiting_input", "{polled}");
    let transcript = polled["transcript"].as_str().expect("transcript");
    assert!(
        transcript.contains("https://example.invalid/device"),
        "{transcript}"
    );
    assert!(transcript.contains("Enter code:"), "{transcript}");
    assert!(
        !transcript.contains('\u{1b}'),
        "ANSI escapes must be stripped: {transcript:?}"
    );

    // Typing the code in the in-app panel reaches the login process's stdin.
    let after_input: Value = client
        .post(format!(
            "{base}/model-access/cli-bridge-login/{session_id}/input"
        ))
        .json(&serde_json::json!({ "input": "WDJB-MJHT" }))
        .send()
        .await
        .expect("send input")
        .json()
        .await
        .expect("input JSON");
    assert_eq!(after_input["session_id"], session_id.as_str());
    assert_eq!(
        String::from_utf8_lossy(&transport.written.lock().expect("written lock")),
        "WDJB-MJHT\r"
    );

    // A finished login reports the typed terminal state.
    *transport.exit_code.lock().expect("exit lock") = Some(0);
    let done: Value = client
        .get(format!("{base}/model-access/cli-bridge-login/{session_id}"))
        .send()
        .await
        .expect("poll finished")
        .json()
        .await
        .expect("finished JSON");
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["exit_code"], 0, "{done}");

    // Cancel is a real termination request on the transport and evicts the id.
    let cancelled: Value = client
        .post(format!(
            "{base}/model-access/cli-bridge-login/{session_id}/cancel"
        ))
        .send()
        .await
        .expect("cancel login")
        .json()
        .await
        .expect("cancel JSON");
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    assert!(*transport.cancelled.lock().expect("cancel lock"));
    let missing = client
        .get(format!("{base}/model-access/cli-bridge-login/{session_id}"))
        .send()
        .await
        .expect("poll evicted");
    assert_eq!(missing.status().as_u16(), 404);
    server.abort();
}

/// Refuses every login start with the given error; starts nothing.
struct RefusingCliLoginLauncher(fn() -> CliBridgeLoginLaunchError);

impl CliBridgeLoginLauncher for RefusingCliLoginLauncher {
    fn launch_login(
        &self,
        _provider: CliBridgeProvider,
    ) -> Result<Arc<dyn InteractiveLoginTransport>, CliBridgeLoginLaunchError> {
        Err((self.0)())
    }
}

/// One account signed in on the test's own store, with its workspace scope.
struct SignedInAccount {
    fixture: AuthenticatedModelLaneFixture,
    headers: reqwest::header::HeaderMap,
}

impl SignedInAccount {
    async fn sign_in(storage: &SurrealStorage, label: &str, channel_token: &str) -> Self {
        use sha2::{Digest, Sha256};
        let channel_hash = hex::encode(Sha256::digest(channel_token.as_bytes()));
        let fixture = AuthenticatedModelLaneFixture::create_with_channel_binding(
            storage, label, &[], Some(&channel_hash),
        )
        .await
        .expect("signed-in account with a workspace");
        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in [
            (SESSION_TOKEN_HEADER, fixture.identity.session_token.as_str()),
            (CHANNEL_BINDING_TOKEN_HEADER, channel_token),
        ] {
            headers.insert(name, value.parse().expect("credential header value"));
        }
        Self { fixture, headers }
    }

    /// The login routes as the backend mounts them for this account.
    async fn serve_logins(
        &self,
        launcher: Arc<dyn CliBridgeLoginLauncher>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
        use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
        let recorder = Arc::new(SurrealFlightRecorder::new(self.fixture.storage.clone(), 7).expect("own test recorder"));
        let app_state = AppState {
            storage: Arc::new(SurrealDatabase::new(self.fixture.storage.clone())),
            surreal: self.fixture.storage.clone(),
            flight_recorder: recorder.clone(),
            diagnostics: recorder,
            llm_client: Arc::new(handshake_core::llm::InMemoryLlmClient::new("unused".into())),
            capability_registry: self.fixture.capabilities.clone(),
            session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
        };
        let state = ModelAccessState::production_for_owner(
            self.fixture.identity.exact.clone(),
            Arc::new(TypedCliAuthProbe::default()),
            launcher,
        );
        serve(authenticated_routes(state, app_state)).await
    }

    /// What this account reads on the live console, from the replay up to a line of its own.
    async fn read_console(&self) -> String {
        let exact = self.fixture.identity.exact.clone();
        let marker = format!("console-read-end-{}", uuid::Uuid::now_v7());
        ConsoleBroadcast::shared().publish(
            ConsoleEntryDraft::new(
                ConsoleSeverity::Info, ConsoleCategory::System, marker.clone(), "end of the read", None,
            )
            .with_resource_scope(exact.clone()),
        );
        let authority = AccountBootstrapState::new(
            Arc::new(SurrealDatabase::new(self.fixture.storage.clone())),
            self.fixture.storage.clone(),
            self.fixture.capabilities.clone(),
        );
        let mounted = ProductLocalResourceScope::from_exact(exact).expect("exact console scope");
        let app = handshake_core::api::console_stream::routes(ConsoleBroadcast::shared(), authority)
            .layer(axum::Extension(mounted));
        let (base, server) = serve(app).await;
        let mut response = reqwest::Client::new()
            .get(format!("{base}/wp1/diagnostics/console/stream"))
            .headers(self.headers.clone())
            .send()
            .await
            .expect("open the console stream");
        assert_eq!(response.status().as_u16(), 200);
        let mut body = String::new();
        tokio::time::timeout(Duration::from_secs(30), async {
            while !body.contains(&marker) {
                let bytes = response.chunk().await.expect("console read").expect("open console stream");
                body.push_str(&String::from_utf8_lossy(&bytes));
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the console did not reach the end marker: {body}"));
        server.abort();
        body
    }
}

/// The cloud-access lines published since the last call. The hub is shared by the whole process and
/// other tests start logins too, so a line counts when it carries the scope of `owner` or `mention`.
fn cloud_access_lines(
    lines: &mut tokio::sync::broadcast::Receiver<ConsoleEntry>,
    owner: &SignedInAccount,
    mention: Option<&str>,
) -> Vec<ConsoleEntry> {
    let mut found = Vec::new();
    loop {
        match lines.try_recv() {
            Ok(line) => {
                if line.category == ConsoleCategory::CloudAccess
                    && (line.resource_scope.as_ref() == Some(&owner.fixture.identity.exact)
                        || mention.is_some_and(|text| line.detail.contains(text)))
                {
                    found.push(line);
                }
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => return found,
            Err(error) => panic!("console lines were lost: {error}"),
        }
    }
}

/// A started login is exactly one console line, readable by the account that started it and by no
/// other signed-in account; a refused start is none.
#[test]
fn cli_login_start_is_one_console_line_for_the_signed_in_owner_only() {
    run_on_large_stack(
        "cli_login_start_is_one_console_line_for_the_signed_in_owner_only",
        Flavor::MultiThread { worker_threads: 2 },
        cli_login_start_is_one_console_line_for_the_signed_in_owner_only_body,
    );
}

async fn cli_login_start_is_one_console_line_for_the_signed_in_owner_only_body() {
    let _lock = NATIVE_BINDING_ENV_LOCK.lock().await;
    let binding = NativeBindingEnv::install();
    let mut store = IsolatedSurrealTestStore::create().await.expect("own login store");
    let owner = SignedInAccount::sign_in(store.storage(), "login-owner", binding.token()).await;
    let other = SignedInAccount::sign_in(store.storage(), "login-other", binding.token()).await;
    let mut lines = ConsoleBroadcast::shared().subscribe();
    let client = reqwest::Client::new();

    let launcher = Arc::new(CapturingCliLoginLauncher::default());
    let (base, server) = owner.serve_logins(launcher.clone()).await;
    let login = |base: &str, provider: &str| {
        client.post(format!("{base}/model-access/cli-bridge/{provider}/login"))
    };

    // Refused before the launcher: no credentials, the session of another account, no such provider.
    for (request, status) in [
        (login(&base, "codex"), 403),
        (login(&base, "codex").headers(other.headers.clone()), 403),
        (login(&base, "gemini").headers(owner.headers.clone()), 404),
    ] {
        let refused = request.send().await.expect("refused login start");
        assert_eq!(refused.status().as_u16(), status);
    }
    assert!(launcher.calls.lock().expect("login calls lock").is_empty());
    // Refused by the launcher itself.
    let refusals: [(fn() -> CliBridgeLoginLaunchError, u16); 2] = [
        (|| CliBridgeLoginLaunchError::Unavailable, 503),
        (|| CliBridgeLoginLaunchError::LaunchFailed, 500),
    ];
    for (error, status) in refusals {
        let (refusing, refusing_server) =
            owner.serve_logins(Arc::new(RefusingCliLoginLauncher(error))).await;
        let refused = login(&refusing, "codex")
            .headers(owner.headers.clone())
            .send()
            .await
            .expect("login start the launcher refuses");
        assert_eq!(refused.status().as_u16(), status);
        refusing_server.abort();
    }
    let after_refusals = cloud_access_lines(&mut lines, &owner, None);
    assert!(after_refusals.is_empty(), "a refused start is no login: {after_refusals:?}");

    let started = login(&base, "codex")
        .headers(owner.headers.clone())
        .send()
        .await
        .expect("login start");
    assert_eq!(started.status().as_u16(), 200);
    let started: Value = started.json().await.expect("login start JSON");
    let session_id = started["session_id"].as_str().expect("login session id");
    let published = cloud_access_lines(&mut lines, &owner, Some(session_id));
    assert_eq!(published.len(), 1, "one start is one line: {published:?}");
    let line = &published[0];
    assert_eq!(line.severity, ConsoleSeverity::Info);
    assert_eq!(line.subject, "cli-bridge:codex");
    assert_eq!(
        line.detail,
        format!("official-CLI login session started in-app (provider=codex, session={session_id})")
    );
    assert_eq!(line.trace_id, None);
    assert_eq!(line.resource_scope.as_ref(), Some(&owner.fixture.identity.exact));

    let seen = owner.read_console().await;
    assert_eq!(seen.matches(session_id).count(), 1, "the owner reads the line once: {seen}");
    let foreign = other.read_console().await;
    assert!(!foreign.contains(session_id), "another account reads the login: {foreign}");
    assert!(!foreign.contains("cli-bridge:"), "another account reads a login: {foreign}");

    server.abort();
    drop((owner, other));
    store.cleanup().await.expect("remove the login store");
}

/// A login session id the backend never issued is a typed 404, and unknown-session
/// input is refused rather than silently accepted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_cli_login_session_is_404_on_poll_input_and_cancel() {
    let (state, _vault) = in_memory_state();
    let (base, server) = start_server(state).await;
    let client = reqwest::Client::new();
    let unknown = "0192f000-0000-7000-8000-000000000000";

    for response in [
        client
            .get(format!("{base}/model-access/cli-bridge-login/{unknown}"))
            .send()
            .await
            .expect("poll unknown"),
        client
            .post(format!(
                "{base}/model-access/cli-bridge-login/{unknown}/cancel"
            ))
            .send()
            .await
            .expect("cancel unknown"),
    ] {
        assert_eq!(response.status().as_u16(), 404);
        let body = response.text().await.expect("body");
        assert!(body.contains("cli_login_session_not_found"), "{body}");
    }

    let input = client
        .post(format!(
            "{base}/model-access/cli-bridge-login/{unknown}/input"
        ))
        .json(&serde_json::json!({ "input": "code" }))
        .send()
        .await
        .expect("input unknown");
    assert_eq!(input.status().as_u16(), 404);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_store_returns_200_and_never_echoes_the_key() {
    const CANARY: &str = "sk-route-canary-DO-NOT-ECHO-0xDEADBEEF";
    let (state, vault) = in_memory_state();
    let (base, server) = start_server(state).await;

    let client = reqwest::Client::new();
    let resp = client
        .put(format!("{base}/model-access/byok/openai/key"))
        .json(&serde_json::json!({ "api_key": CANARY }))
        .send()
        .await
        .expect("send store request");
    assert_eq!(resp.status().as_u16(), 200, "store must succeed");
    let body = resp.text().await.expect("read body");
    assert!(
        !body.contains(CANARY),
        "the response body must NEVER echo the key: {body}"
    );
    assert!(
        body.contains("\"status\":\"configured\""),
        "store returns a non-secret confirmation: {body}"
    );

    // The store path actually reached the vault (not just returned 200): the key
    // round-trips back OUT of the shared in-memory vault under the provider lane.
    let stored = vault
        .get(ByokProvider::OpenAi.vault_lane())
        .expect("key stored under the openai vault lane");
    assert_eq!(stored.as_str(), CANARY, "the key was written to the vault");

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_store_vault_failure_logs_only_stable_error_code() {
    const CANARY: &str = "sk-route-vault-error-canary-NEVER-ECHO";
    let trace_buffer = capture_tracing();
    let state = ModelAccessState::with_provider(Arc::new(EchoingFailProvider));
    let (base, server) = start_server(state).await;

    let response = reqwest::Client::new()
        .put(format!("{base}/model-access/byok/openai/key"))
        .json(&serde_json::json!({ "api_key": CANARY }))
        .send()
        .await
        .expect("send failing store request");
    assert_eq!(response.status().as_u16(), 500);
    let body = response.text().await.expect("read stable error body");
    let tracing = String::from_utf8_lossy(&trace_buffer.0.lock().unwrap()).into_owned();

    assert!(body.contains("vault_error"), "{body}");
    assert!(tracing.contains("model-access-tracing-live"), "tracing capture must be live");
    assert!(tracing.contains("keychain_backend"), "stable vault error class must be logged");
    assert!(!body.contains(CANARY), "response leaked submitted key: {body}");
    assert!(!tracing.contains(CANARY), "tracing leaked submitted key: {tracing}");

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_gemini_is_404_excluded() {
    let (state, vault) = in_memory_state();
    let (base, server) = start_server(state).await;

    let client = reqwest::Client::new();
    let resp = client
        .put(format!("{base}/model-access/byok/gemini/key"))
        .json(&serde_json::json!({ "api_key": "sk-should-never-be-stored" }))
        .send()
        .await
        .expect("send gemini store request");
    assert_eq!(
        resp.status().as_u16(),
        404,
        "Gemini is not an offered BYOK provider"
    );

    // Nothing was stored for any offered lane.
    assert!(vault.list_lanes().expect("list").is_empty());

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_empty_key_is_400() {
    let (state, _vault) = in_memory_state();
    let (base, server) = start_server(state).await;

    let client = reqwest::Client::new();
    let resp = client
        .put(format!("{base}/model-access/byok/openai/key"))
        .json(&serde_json::json!({ "api_key": "" }))
        .send()
        .await
        .expect("send empty-key request");
    assert_eq!(
        resp.status().as_u16(),
        400,
        "an empty API key is rejected before touching the vault"
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keychain_unavailable_is_503() {
    let state = ModelAccessState::with_provider(Arc::new(KeychainUnavailableProvider));
    let (base, server) = start_server(state).await;

    let client = reqwest::Client::new();
    let resp = client
        .put(format!("{base}/model-access/byok/anthropic/key"))
        .json(&serde_json::json!({ "api_key": "sk-real-key-but-no-keychain" }))
        .send()
        .await
        .expect("send store request");
    assert_eq!(
        resp.status().as_u16(),
        503,
        "a disabled keychain fails closed with 503, never a plaintext fallback"
    );
    let body = resp.text().await.expect("read body");
    assert!(
        body.contains("keychain_unavailable"),
        "503 carries the stable error code: {body}"
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_providers_reflects_configured_and_excludes_gemini() {
    const CANARY: &str = "sk-enum-canary-NEVER-OVER-HTTP";
    let (state, _vault) = in_memory_state();
    let (base, server) = start_server(state).await;

    let client = reqwest::Client::new();
    // Store a key for openai, then enumerate.
    let store = client
        .put(format!("{base}/model-access/byok/openai/key"))
        .json(&serde_json::json!({ "api_key": CANARY }))
        .send()
        .await
        .expect("store");
    assert_eq!(store.status().as_u16(), 200);

    let resp = client
        .get(format!("{base}/model-access/providers"))
        .send()
        .await
        .expect("enumerate");
    assert_eq!(resp.status().as_u16(), 200);
    let body = resp.text().await.expect("body");
    assert!(
        !body.contains(CANARY),
        "the non-secret enumeration must NEVER carry key material: {body}"
    );

    let v: Value = serde_json::from_str(&body).expect("json");
    let byok = v["byok"].as_array().expect("byok array");
    let openai = byok
        .iter()
        .find(|r| r["provider"] == "openai")
        .expect("openai row");
    assert_eq!(
        openai["status"], "configured",
        "the stored key shows configured"
    );
    let anthropic = byok
        .iter()
        .find(|r| r["provider"] == "anthropic")
        .expect("anthropic row");
    assert_eq!(
        anthropic["status"], "unavailable",
        "un-keyed provider is unavailable"
    );
    assert!(
        byok.iter().all(|r| r["provider"] != "gemini"),
        "Gemini is never an offered BYOK row"
    );
    assert!(
        v["excluded"]
            .as_array()
            .expect("excluded array")
            .iter()
            .any(|e| e == "gemini"),
        "Gemini is surfaced only as an explicit exclusion"
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_provider_probe_still_answers_the_list_with_nothing_available() {
    struct BrokenProbe;
    impl CliBridgeAuthStatusProbe for BrokenProbe {
        fn auth_status(&self, _provider: CliBridgeProvider) -> CliBridgeAuthStatus {
            panic!("injected probe failure")
        }
    }
    let provider = InMemoryProvider {
        vault: Arc::new(InMemorySecretsVault::default()),
    };
    let state =
        ModelAccessState::with_provider_and_cli_auth_probe(Arc::new(provider), Arc::new(BrokenProbe));
    let (base, server) = start_server(state).await;
    let answer = reqwest::get(format!("{base}/model-access/providers"))
        .await
        .expect("enumerate");
    assert_eq!(answer.status().as_u16(), 200);
    let listed: Value = answer.json().await.expect("json");
    for (kind, field) in [("byok", "status"), ("cli_bridge", "auth_status")] {
        let rows = listed[kind].as_array().expect("provider rows");
        assert!(!rows.is_empty(), "{kind}: {listed}");
        assert!(
            rows.iter().all(|row| row[field] == "unavailable"),
            "{kind}: {listed}"
        );
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_bridge_typed_status_wire_mapping_excludes_account_fields_and_gemini() {
    let vault = Arc::new(InMemorySecretsVault::default());
    let probe = Arc::new(TypedCliAuthProbe::default());
    let state = ModelAccessState::with_provider_and_cli_auth_probe(
        Arc::new(InMemoryProvider { vault }),
        probe.clone(),
    );
    let (base, server) = start_server(state).await;
    let client = reqwest::Client::new();

    for (typed_status, wire_status) in [
        (CliBridgeAuthStatus::LoggedIn, "logged_in"),
        (CliBridgeAuthStatus::LoggedOut, "logged_out"),
        (CliBridgeAuthStatus::Expired, "expired"),
    ] {
        probe.set_all(typed_status);
        let response = client
            .get(format!("{base}/model-access/providers"))
            .send()
            .await
            .expect("enumerate CLI auth status");
        assert_eq!(response.status().as_u16(), 200);
        let body = response.text().await.expect("auth status body");
        assert!(
            !body.contains("access_token")
                && !body.contains("refresh_token")
                && !body.contains("\"email\""),
            "the typed fake status surface unexpectedly contained account fields: {body}"
        );
        let value: Value = serde_json::from_str(&body).expect("auth status JSON");
        let rows = value["cli_bridge"].as_array().expect("CLI bridge rows");
        assert_eq!(rows.len(), 2, "only Claude Code and Codex are offered");
        for provider in ["claude_code", "codex"] {
            let row = rows
                .iter()
                .find(|row| row["provider"] == provider)
                .unwrap_or_else(|| panic!("{provider} auth row"));
            assert_eq!(row["auth_status"], wire_status, "{provider} auth state");
        }
        assert!(
            rows.iter()
                .all(|row| row["provider"] != "gemini" && row["provider"] != "gemini_cli"),
            "Gemini must never be offered or probed: {rows:?}"
        );
    }

    let calls = probe.calls();
    assert_eq!(calls.len(), 6, "two offered providers across three probes");
    assert!(
        calls.iter().all(|provider| matches!(
            provider,
            CliBridgeProvider::ClaudeCode | CliBridgeProvider::Codex
        )),
        "the auth probe must never receive Gemini or any unknown provider"
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_byok_key_is_idempotent_and_updates_status() {
    const CANARY: &str = "sk-delete-canary-NEVER-OVER-HTTP";
    let (state, vault) = in_memory_state();
    let (base, server) = start_server(state).await;

    let client = reqwest::Client::new();
    let store = client
        .put(format!("{base}/model-access/byok/openai/key"))
        .json(&serde_json::json!({ "api_key": CANARY }))
        .send()
        .await
        .expect("store");
    assert_eq!(store.status().as_u16(), 200);
    assert!(
        vault
            .get(ByokProvider::OpenAi.vault_lane())
            .expect("stored key")
            .as_str()
            == CANARY,
        "precondition: the key was stored in the vault"
    );

    for attempt in 1..=2 {
        let resp = client
            .delete(format!("{base}/model-access/byok/openai/key"))
            .send()
            .await
            .unwrap_or_else(|err| panic!("delete attempt {attempt}: {err}"));
        assert_eq!(
            resp.status().as_u16(),
            200,
            "delete attempt {attempt} must be idempotent"
        );
        let body = resp.text().await.expect("read delete body");
        assert!(
            !body.contains(CANARY),
            "delete response must NEVER echo the key: {body}"
        );
        assert!(
            body.contains("\"status\":\"unavailable\""),
            "delete returns non-secret unavailable status: {body}"
        );
    }

    assert!(
        vault.get(ByokProvider::OpenAi.vault_lane()).is_err(),
        "delete removes the key from the vault"
    );

    let providers = client
        .get(format!("{base}/model-access/providers"))
        .send()
        .await
        .expect("enumerate after delete");
    assert_eq!(providers.status().as_u16(), 200);
    let body = providers.text().await.expect("provider body");
    assert!(
        !body.contains(CANARY),
        "enumeration after delete must not expose the old key: {body}"
    );
    let v: Value = serde_json::from_str(&body).expect("json");
    let byok = v["byok"].as_array().expect("byok array");
    let openai = byok
        .iter()
        .find(|r| r["provider"] == "openai")
        .expect("openai row");
    assert_eq!(
        openai["status"], "unavailable",
        "deleted key must show unavailable"
    );

    server.abort();
}
