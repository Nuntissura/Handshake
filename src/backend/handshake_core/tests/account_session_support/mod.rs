//! WP-KERNEL-012 MT-109 / Master Spec LM-RLS-002: shared authenticated-record-user fixture for
//! backend route harnesses.
//!
//! Every protected document / Loom / workspace / code-navigation route authorizes ONLY a persisted
//! account session (`x-hsk-session-token`) bound to the live native-MCP channel
//! (`x-hsk-channel-binding-token`) and answers a constant 403 otherwise. Route harnesses therefore
//! run their positive paths as an authenticated record user:
//!
//! * [`NativeBindingEnv`] installs a live native-MCP binding for THIS test process through the
//!   product's own `api::stage::current_process_native_session_binding`;
//! * [`OwnerSession::provision`] provisions an `Owner` account / `human_account` principal / access
//!   space whose session is bound to that binding's hash (`provision_principal`);
//! * [`OwnerSession::create_workspace`] creates the workspace through the real `POST /workspaces`
//!   route as that owner, so it carries its account-owned protected resource and grant;
//! * [`OwnerSession::apply`] / [`OwnerSession::client`] attach the two credential headers.
//!
//! Mirrors the in-crate reference fixture `api::workspaces::tests::{WorkspaceBindingFixture,
//! workspace_test_principal, create_owned_test_workspace}` using only public `handshake_core` API.
//!
//! `HANDSHAKE_STAGE_BINDING_FILE` is process-global: every test in a binary that installs a binding
//! (through this module or a file-local binding fixture) MUST hold [`NATIVE_BINDING_ENV_LOCK`].
#![allow(dead_code)]

use handshake_core::api::account_scope::ProductLocalResourceScope;
use handshake_core::storage::surreal::SurrealStorage;
use handshake_core::AppState;
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const SESSION_TOKEN_HEADER: &str = "x-hsk-session-token";
pub const CHANNEL_BINDING_TOKEN_HEADER: &str = "x-hsk-channel-binding-token";

/// Capabilities delegated to the harness Owner principal (same set as the in-crate reference
/// fixture `api::workspaces::tests::workspace_test_principal`).
const OWNER_CAPABILITIES: [&str; 7] = [
    "fs.read",
    "fs.write",
    "fr.read",
    "fr.ingest.runtime_chat",
    "fr.ingest.native_editor",
    "memory.read",
    "memory.propose",
];

/// The single per-binary guard for the process-global `HANDSHAKE_STAGE_BINDING_FILE`.
pub static NATIVE_BINDING_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A live native-MCP binding for this test process. Install only while holding
/// [`NATIVE_BINDING_ENV_LOCK`]; dropping it restores the previous env value and removes the file.
pub struct NativeBindingEnv {
    token: String,
    path: std::path::PathBuf,
    previous: Option<std::ffi::OsString>,
}

impl NativeBindingEnv {
    pub fn install() -> Self {
        let token = sha256_hex(uuid::Uuid::now_v7().as_bytes());
        let path = std::env::temp_dir().join(format!(
            "handshake-account-session-binding-{}.json",
            uuid::Uuid::now_v7()
        ));
        std::fs::write(
            &path,
            serde_json::to_vec(
                &handshake_core::api::stage::current_process_native_session_binding(&token),
            )
            .expect("serialize account-session native binding"),
        )
        .expect("write account-session native binding");
        let previous = std::env::var_os("HANDSHAKE_STAGE_BINDING_FILE");
        std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", &path);
        Self {
            token,
            path,
            previous,
        }
    }

    pub fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for NativeBindingEnv {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", value),
            None => std::env::remove_var("HANDSHAKE_STAGE_BINDING_FILE"),
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// An authenticated Owner record user: persisted account session + the live channel token it is
/// bound to.
#[derive(Clone, Debug)]
pub struct OwnerSession {
    pub session_token: String,
    pub channel_binding_token: String,
    pub account_id: String,
    pub principal_id: String,
    pub access_space_id: String,
    pub session_id: String,
    pub actor_id: String,
}

impl OwnerSession {
    /// Provision an Owner principal/session bound to `channel_binding_token`, which MUST be the
    /// token of the binding currently installed in `HANDSHAKE_STAGE_BINDING_FILE`.
    pub async fn provision(storage: &SurrealStorage, channel_binding_token: &str) -> Self {
        Self::provision_with_capabilities(storage, channel_binding_token, &[]).await
    }

    /// [`OwnerSession::provision`] whose principal (and therefore session) is additionally
    /// delegated `extra` capabilities, for routes that require a capability no Owner holds by
    /// default (MT-155: `kernel.product_screenshot_capture.execute`).
    pub async fn provision_with_capabilities(
        storage: &SurrealStorage,
        channel_binding_token: &str,
        extra: &[&str],
    ) -> Self {
        if !storage
            .reconciliation_principal_is_provisioned()
            .await
            .expect("read reconciliation principal provisioning state")
        {
            storage
                .provision_reconciliation_principal(&[], None)
                .await
                .expect("provision reconciliation service principal");
        }
        let key = format!("route-harness-owner-{}", uuid::Uuid::now_v7());
        let mut capabilities = OWNER_CAPABILITIES.map(str::to_owned).to_vec();
        capabilities.extend(extra.iter().map(|capability| (*capability).to_owned()));
        let principal = storage
            .provision_principal(
                &key,
                &key,
                "human_account",
                &key,
                "Operator",
                &capabilities,
                &key,
                Some(&sha256_hex(channel_binding_token.as_bytes())),
                std::time::Duration::from_secs(3600),
            )
            .await
            .expect("provision Owner principal bound to the live native binding");
        Self {
            session_token: principal.session.token,
            channel_binding_token: channel_binding_token.to_owned(),
            account_id: principal.identity.account_id,
            principal_id: principal.identity.principal_id,
            access_space_id: principal.identity.access_space_id,
            session_id: principal.session.session_id,
            actor_id: key,
        }
    }

    /// Names the principal as the app does: there `actor_id` is the id of the principal, and the receipt of an
    /// imported Loom file accepts no other name. Only for tests that import a file; others use the generated name
    /// as the key of the account.
    pub async fn named_as_in_the_app(mut self, storage: &SurrealStorage) -> Self {
        let binding = json!({ "key": self.actor_id });
        let renamed = storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values::<surrealdb::types::Value, _>(
                            "UPDATE principals SET actor_id = record::id(id) WHERE principal_key = $key RETURN VALUE id;",
                            binding,
                        )
                        .await
                })
            })
            .await
            .expect("name the harness Owner as the app does");
        assert_eq!(renamed.len(), 1, "one principal gets the name");
        self.actor_id = self.principal_id.clone();
        self
    }

    /// The two credential headers every protected route requires.
    pub fn headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            SESSION_TOKEN_HEADER,
            HeaderValue::from_str(&self.session_token).expect("session token header value"),
        );
        headers.insert(
            CHANNEL_BINDING_TOKEN_HEADER,
            HeaderValue::from_str(&self.channel_binding_token)
                .expect("channel binding token header value"),
        );
        headers
    }

    /// Attach the credential headers to one request.
    pub fn apply(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request
            .header(SESSION_TOKEN_HEADER, &self.session_token)
            .header(CHANNEL_BINDING_TOKEN_HEADER, &self.channel_binding_token)
    }

    /// A client that sends the credential headers on every request. A header set explicitly on a
    /// request (for example a deliberately invalid session token) replaces the default.
    pub fn client(&self) -> reqwest::Client {
        reqwest::Client::builder()
            .default_headers(self.headers())
            .build()
            .expect("build account-session reqwest client")
    }

    /// What the backend holds once this session has opened `workspace_id`. Layer it on the router as
    /// an `axum::Extension`, as the production mount does.
    pub fn mounted_scope(&self, workspace_id: &str) -> ProductLocalResourceScope {
        ProductLocalResourceScope::from_json(
            &json!({
                "schema_version": 1,
                "scope": {
                    "owner_account_id": self.account_id,
                    "actor_principal_id": self.principal_id,
                    "authenticated_session_id": self.session_id,
                    "access_space_id": self.access_space_id,
                    "workspace_id": workspace_id,
                },
            })
            .to_string(),
        )
        .expect("scope of the opened workspace")
    }

    /// Create a workspace through the real `POST /workspaces` route as this Owner.
    pub async fn create_workspace(&self, state: &AppState) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind workspace-create loopback listener");
        let addr = listener
            .local_addr()
            .expect("workspace-create listener addr");
        let app = handshake_core::api::workspaces::routes(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("workspace-create route server");
        });
        let response = self
            .apply(reqwest::Client::new().post(format!("http://{addr}/workspaces")))
            .json(&json!({ "name": format!("route-harness-ws-{}", uuid::Uuid::now_v7()) }))
            .send()
            .await
            .expect("send owner POST /workspaces");
        let status = response.status();
        let body: Value = response
            .json()
            .await
            .expect("owner POST /workspaces response JSON");
        server.abort();
        let _ = server.await;
        assert_eq!(
            status,
            reqwest::StatusCode::CREATED,
            "owner workspace create through POST /workspaces must succeed: {body}"
        );
        body["id"]
            .as_str()
            .expect("POST /workspaces returns the workspace id")
            .to_owned()
    }
}

/// Lock + installed binding + provisioned Owner, held for one test body.
///
/// Field order is drop order: the Owner handle, then the binding (restores the env), then the lock.
pub struct AccountFixture {
    pub owner: OwnerSession,
    binding: NativeBindingEnv,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl AccountFixture {
    /// Take [`NATIVE_BINDING_ENV_LOCK`], install a fresh live binding and provision an Owner bound
    /// to it. Do NOT call while already holding the lock (use [`OwnerSession::provision`] with the
    /// already-installed binding's token instead).
    pub async fn install(storage: &SurrealStorage) -> Self {
        let lock = NATIVE_BINDING_ENV_LOCK.lock().await;
        let binding = NativeBindingEnv::install();
        let owner = OwnerSession::provision(storage, binding.token()).await;
        Self {
            owner,
            binding,
            _lock: lock,
        }
    }

    /// [`AccountFixture::install`] with an Owner [`OwnerSession::named_as_in_the_app`].
    pub async fn install_named_as_in_the_app(storage: &SurrealStorage) -> Self {
        let mut fixture = Self::install(storage).await;
        fixture.owner = fixture.owner.clone().named_as_in_the_app(storage).await;
        fixture
    }

    pub fn binding_token(&self) -> &str {
        self.binding.token()
    }
}

/// Another principal and session of `owner`'s account whose actor id is `actor`, for the Atelier
/// routes: `operator` is the person, any other name is a local model.
pub async fn same_account_actor(
    storage: &SurrealStorage,
    owner: &OwnerSession,
    actor: &str,
) -> OwnerSession {
    let principal = storage
        .provision_principal(
            &owner.actor_id,
            &format!("{}-{actor}", owner.actor_id),
            if actor == "operator" {
                "human_account"
            } else {
                "local_model"
            },
            actor,
            "Operator",
            &["fs.read".to_owned(), "fs.write".to_owned()],
            &owner.actor_id,
            Some(&hex::encode(Sha256::digest(
                owner.channel_binding_token.as_bytes(),
            ))),
            std::time::Duration::from_secs(3600),
        )
        .await
        .expect("provision same-account principal and session");
    assert_eq!(principal.identity.account_id, owner.account_id);
    OwnerSession {
        session_token: principal.session.token,
        channel_binding_token: owner.channel_binding_token.clone(),
        account_id: principal.identity.account_id,
        principal_id: principal.identity.principal_id,
        access_space_id: principal.identity.access_space_id,
        session_id: principal.session.session_id,
        actor_id: actor.to_owned(),
    }
}

impl std::ops::Deref for AccountFixture {
    type Target = OwnerSession;

    fn deref(&self) -> &OwnerSession {
        &self.owner
    }
}
