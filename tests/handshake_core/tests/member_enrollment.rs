//! What belongs to one login only. A member enrollment reads its workspace: an administrator sees it, a login without
//! the right does not. And the receipt of a save can be claimed by the account that saved, by nobody else.
//! With the real store, its schema and its logins.

use std::sync::Arc;
use std::time::Duration;

use handshake_core::api::{authority, flight_recorder, knowledge_documents, workspaces};
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
use handshake_core::flight_recorder::EventFilter;
use handshake_core::llm::DisabledLlmClient;
use handshake_core::storage::surreal::resource_authority::{
    ProvisionedIdentity, ResourceAction, ResourceGrantSpec, ResourceKind,
};
use handshake_core::storage::surreal::DEFAULT_STORE_DIRECTORY;
use handshake_core::storage::{
    init_control_plane_storage_with_config, ControlPlaneStorageConfig, NewWorkspace, WriteContext,
};
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use handshake_core::AppState;
use reqwest::Method;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surrealdb::engine::local::{Db, RocksDb};
use surrealdb::opt::auth::Record;
use surrealdb::types::SurrealValue;
use surrealdb::Surreal;

const RIGHTS: [&str; 2] = [
    "account.identity.enroll",
    "account.identity.member_profile.assign",
];

#[derive(SurrealValue)]
struct Login {
    token_hash: String,
    channel_binding_hash: Option<String>,
}

/// The name of the parent workspace, as this login reads it through the administration row.
async fn parent(store: &Surreal<Db>, token: &str, channel: &str) -> Vec<Option<String>> {
    let person = store.clone();
    person.use_ns("handshake").use_db("primary").await.unwrap();
    let params = Login {
        token_hash: hex::encode(Sha256::digest(token.as_bytes())),
        channel_binding_hash: Some(channel.to_owned()),
    };
    let access = "authenticated_session".to_owned();
    let login = Record {
        namespace: "handshake".to_owned(),
        database: "primary".to_owned(),
        access,
        params,
    };
    person.signin(login).await.unwrap();
    let read = "SELECT VALUE parent_resource_id.external_resource_id FROM protected_resources:administration;";
    person
        .query(read)
        .await
        .unwrap()
        .check()
        .unwrap()
        .take(0)
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn only_an_enrollment_administrator_reads_the_parent_workspace() {
    let folder = tempfile::tempdir().unwrap();
    let config = ControlPlaneStorageConfig::resolve(None, folder.path().to_str()).unwrap();
    let store = Box::pin(init_control_plane_storage_with_config(&config))
        .await
        .unwrap();
    let system = WriteContext::system(None);
    let space = store.database.create_workspace(
        &system,
        NewWorkspace {
            name: "one".to_owned(),
        },
    );
    let space = space.await.unwrap().id;
    let channel = hex::encode(Sha256::digest(b"channel"));
    let sign_in = |name: &'static str, rights: &[&str]| {
        let (surreal, channel) = (store.surreal.clone(), channel.clone());
        let rights: Vec<String> = rights.iter().map(|right| right.to_string()).collect();
        async move {
            let hour = Duration::from_secs(3600);
            surreal
                .provision_principal(
                    "account",
                    name,
                    "human_account",
                    name,
                    "Operator",
                    &rights,
                    "space",
                    Some(&channel),
                    hour,
                )
                .await
                .unwrap()
        }
    };
    let administrator = sign_in("administrator", &RIGHTS).await;
    let ungranted = sign_in("ungranted", &RIGHTS).await;
    let reader = sign_in("reader", &["fs.read"]).await;
    store
        .surreal
        .register_workspace_resource(&administrator.identity, &space)
        .await
        .unwrap();
    store.surreal.shutdown().await.unwrap();
    drop(store);

    // One administration row below the workspace. The reader has its grants too, but not the rights in the login.
    let store: Surreal<Db> = Surreal::new::<RocksDb>(folder.path().join(DEFAULT_STORE_DIRECTORY))
        .await
        .unwrap();
    store.use_ns("handshake").use_db("primary").await.unwrap();
    let mut setup = "LET $workspace = (SELECT * FROM protected_resources WHERE resource_kind = 'workspace')[0];
        CREATE protected_resources:administration CONTENT { resource_kind: 'account_administration',
            external_resource_id: <string>rand::uuid::v7(), parent_resource_id: $workspace.id,
            owner_account_id: $workspace.owner_account_id, created_by_principal_id: $workspace.created_by_principal_id,
            access_space_id: $workspace.access_space_id, schema_version: 1, lifecycle_state: 'active',
            policy_version: 1, classification: 'account_private', storage_locator_hash: $workspace.storage_locator_hash,
            account_administration_lifetime: { mode: 'no_expiry' }, created_at: time::now(), updated_at: time::now() };"
        .to_owned();
    for who in [&administrator, &reader] {
        for (action, right) in [("create", RIGHTS[0]), ("update", RIGHTS[1])] {
            setup += &format!(
                "CREATE resource_grants CONTENT {{ account_id: $workspace.owner_account_id,
                    principal_id: type::record('principals', '{}'), access_space_id: $workspace.access_space_id,
                    resource_id: protected_resources:administration, actions: ['{action}'], capability_ids: ['{right}'],
                    delegation_chain: [], status: 'active', grant_version: 1, policy_version: 1,
                    created_at: time::now(), updated_at: time::now() }};",
                who.identity.principal_id
            );
        }
    }
    store.query(setup).await.unwrap().check().unwrap();

    assert_eq!(
        parent(&store, &administrator.session.token, &channel).await,
        [Some(space)]
    );
    for who in [&ungranted, &reader] {
        let seen = parent(&store, &who.session.token, &channel).await;
        assert!(
            seen.iter().all(Option::is_none),
            "{}: {seen:?}",
            who.session.principal_id
        );
    }
}

struct Caller {
    address: String,
    channel: String,
    session: String,
}

impl Caller {
    async fn send(&self, method: Method, path: &str, body: Value) -> (u16, Value) {
        let request = reqwest::Client::new()
            .request(method, format!("{}{path}", self.address))
            .header("x-hsk-channel-binding-token", &self.channel)
            .header("x-hsk-session-token", &self.session)
            .header("x-hsk-actor-id", "a name that the client chose")
            .header("x-hsk-actor-kind", "operator")
            .header("x-hsk-kernel-task-run-id", "task")
            .header("x-hsk-session-run-id", "run")
            .header("x-hsk-correlation-id", "save")
            .json(&body);
        let answer = request.send().await.unwrap();
        (
            answer.status().as_u16(),
            answer.json().await.unwrap_or(Value::Null),
        )
    }

    async fn done(&self, method: Method, path: &str, body: Value) -> Value {
        let (status, answer) = self.send(method, path, body).await;
        assert!((200..300).contains(&status), "{path}: {status} {answer}");
        answer
    }
}

fn event(kind: &str, payload: Value) -> Value {
    json!({
        "schema_version": "hsk.native_editor@0.1", "event_id": uuid::Uuid::new_v4().to_string(),
        "ts_utc": chrono::Utc::now().to_rfc3339(), "kind": kind, "pane_id": "pane", "payload": payload,
    })
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn only_the_account_that_saved_claims_the_receipt() {
    let folder = tempfile::tempdir().unwrap();
    let id = || uuid::Uuid::new_v4().simple().to_string();
    let channel = id() + &id();
    let binding = folder.path().join("channel.json");
    let bound = handshake_core::api::stage::current_process_native_session_binding(&channel);
    std::fs::write(&binding, bound.to_string()).unwrap();
    std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", &binding);
    let data = folder.path().join("store");
    std::fs::create_dir(&data).unwrap();
    let config = ControlPlaneStorageConfig::resolve(None, data.to_str()).unwrap();
    let store = Box::pin(init_control_plane_storage_with_config(&config))
        .await
        .unwrap();
    let recorder = || Arc::new(SurrealFlightRecorder::new(store.surreal.clone(), 7).unwrap());
    let state = AppState {
        storage: store.database.clone(),
        surreal: store.surreal.clone(),
        flight_recorder: recorder(),
        diagnostics: recorder(),
        llm_client: Arc::new(DisabledLlmClient::new_recorded(
            "none".to_owned(),
            "no model in this check".to_owned(),
            recorder(),
        )),
        capability_registry: Arc::new(CapabilityRegistry::new()),
        session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
    };
    let routes = authority::routes(state.clone())
        .merge(workspaces::routes(state.clone()))
        .merge(knowledge_documents::routes(state.clone()))
        .merge(flight_recorder::routes(state.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let caller = |session: &str| Caller {
        address: address.clone(),
        channel: channel.clone(),
        session: session.to_owned(),
    };

    // A is the person of the first setup, with the login that the app makes.
    let door = caller("");
    let account = json!({"account_name": "owner", "password": id()});
    door.done(Method::POST, "/authority/setup", account.clone())
        .await;
    let login = door.done(Method::POST, "/authority/login", account).await;
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    let owner = ProvisionedIdentity {
        account_id: text(&login["account_id"]),
        principal_id: text(&login["principal_id"]),
        access_space_id: text(&login["access_space_id"]),
    };
    let proof = json!({"account_id": owner.account_id, "principal_id": owner.principal_id,
        "access_space_id": owner.access_space_id, "authentication_token": login["token"]});
    let opened = door.done(Method::POST, "/authority/session", proof).await;
    let a = caller(opened["session_token"].as_str().unwrap());

    let words = |text: &str| {
        json!({"type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": text}]}]})
    };
    let space = a.done(Method::POST, "/workspaces", json!({"name": "one"}));
    let space = text(&space.await["id"]);
    let note = json!({"workspace_id": space, "title": "note", "content_json": words("first")});
    let made = a.done(Method::POST, "/knowledge/documents", note).await;
    let made = made.get("document").unwrap_or(&made);
    let note = text(&made["rich_document_id"]);
    let change = json!({"expected_version": made["doc_version"], "content_json": words("second")});
    let path = format!("/knowledge/documents/{note}");
    let saved = a.done(Method::PUT, &format!("{path}/save"), change).await;

    // B is another login of the same account. It may read the note and write events, as A may.
    let rights = ["fs.read", "fr.read", "fr.ingest.native_editor"].map(str::to_owned);
    let (hash, hour) = (
        hex::encode(Sha256::digest(channel.as_bytes())),
        Duration::from_secs(3600),
    );
    let b = store
        .surreal
        .provision_principal(
            "owner",
            "second",
            "human_account",
            "second",
            "Operator",
            &rights,
            &owner.principal_id,
            Some(&hash),
            hour,
        )
        .await
        .unwrap();
    assert_eq!(b.identity.access_space_id, owner.access_space_id);
    assert_ne!(b.identity.principal_id, owner.principal_id);
    for (kind, external, action, rights) in [
        (
            ResourceKind::Workspace,
            &space,
            ResourceAction::Read,
            &rights[..1],
        ),
        (
            ResourceKind::RichDocument,
            &note,
            ResourceAction::Read,
            &rights[..1],
        ),
        (
            ResourceKind::FlightRecorder,
            &space,
            ResourceAction::Create,
            &rights[1..],
        ),
    ] {
        let found = store
            .surreal
            .register_protected_resource(&owner, kind, external, None, "private");
        let spec = ResourceGrantSpec {
            principal_id: b.identity.principal_id.clone(),
            resource_id: found.await.unwrap().resource_id,
            actions: vec![action],
            capability_ids: rights.to_vec(),
            expires_at: None,
            delegation_chain: Vec::new(),
        };
        let granted = store
            .surreal
            .grant_resource(&owner.account_id, &owner.access_space_id, spec);
        granted.await.unwrap();
    }
    let b = caller(&b.session.token);
    let record = format!("/workspaces/{space}/flight_recorder/native_editor_event");
    b.done(Method::GET, &path, Value::Null).await;
    let edit = event("code_edit", json!({"file_path": "a.rs", "line_delta": 1}));
    b.done(Method::POST, &record, edit).await;

    let claim = event(
        "document_saved",
        json!({
            "document_id": note, "content_hash": saved["document"]["content_sha256"],
            "save_receipt_event_id": saved["save_receipt_event_id"], "actor_kind": "operator",
            "kernel_task_run_id": "task", "session_run_id": text(&opened["session_id"]), "correlation_id": "save",
        }),
    );
    let sent = uuid::Uuid::parse_str(claim["event_id"].as_str().unwrap()).unwrap();
    let stored = flight_recorder::workspace_scoped_fr_event_id(&space, sent);
    let kept = || async {
        let filter = EventFilter {
            event_id: Some(stored),
            ..Default::default()
        };
        let events = state.flight_recorder.list_events(filter).await.unwrap();
        let key = stored.to_string();
        let rows = state
            .storage
            .list_kernel_events_for_aggregate("native_editor_event", &key);
        (events.len(), rows.await.unwrap().len())
    };
    let (status, refused) = b.send(Method::POST, &record, claim.clone()).await;
    assert_eq!(
        (status, &refused["error"]),
        (400, &json!("HSK-400-INVALID-EVENT")),
        "{refused}"
    );
    assert_eq!(kept().await, (0, 0));

    // The same claim, word for word, from the account that saved.
    a.done(Method::POST, &record, claim).await;
    assert_eq!(kept().await, (1, 2));
}
