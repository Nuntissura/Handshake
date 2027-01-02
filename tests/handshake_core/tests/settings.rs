//! Who changes settings: the person, never a model. With the real routes, store and logins.

use std::sync::Arc;
use std::time::Duration;

use handshake_core::api::{account_settings, preferences, workspaces};
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
use handshake_core::llm::DisabledLlmClient;
use handshake_core::storage::surreal::resource_authority::{ProvisionedPrincipal, ResourceAction, ResourceGrantSpec};
use handshake_core::storage::{
    init_control_plane_storage_with_config, ControlPlaneStorageConfig, NewWorkspace, WriteContext,
};
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use handshake_core::AppState;
use reqwest::Method;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

struct Caller {
    address: String,
    channel: String,
    session: String,
}

impl Caller {
    /// Every caller says that it is a person. Only the login may decide that.
    async fn send(&self, method: Method, path: &str, body: Value) -> (u16, Value) {
        let request = reqwest::Client::new()
            .request(method, format!("{}/{path}", self.address))
            .header("x-hsk-channel-binding-token", &self.channel)
            .header("x-hsk-session-token", &self.session)
            .header("x-hsk-actor-kind", "human")
            .header("x-hsk-actor-id", "owner")
            .json(&body);
        let answer = request.send().await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.send(Method::GET, path, Value::Null).await
    }
}

#[cfg(windows)]
#[test]
fn a_model_proposes_and_only_the_person_changes_settings() {
    // The stack of a thread as in the product.
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(10 * 1024 * 1024).build().unwrap();
    runtime.block_on(runtime.spawn(steps())).unwrap();
}

#[cfg(windows)]
async fn steps() {
    let folder = tempfile::tempdir().unwrap();
    let channel = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let binding = folder.path().join("channel.json");
    let bound = handshake_core::api::stage::current_process_native_session_binding(&channel);
    std::fs::write(&binding, bound.to_string()).unwrap();
    std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", &binding);
    let data = folder.path().join("store");
    std::fs::create_dir(&data).unwrap();

    let config = ControlPlaneStorageConfig::resolve(None, data.to_str()).unwrap();
    let store = Box::pin(init_control_plane_storage_with_config(&config)).await.unwrap();
    let recorder = || Arc::new(SurrealFlightRecorder::new(store.surreal.clone(), 7).unwrap());
    let state = AppState {
        storage: store.database.clone(),
        surreal: store.surreal.clone(),
        flight_recorder: recorder(),
        diagnostics: recorder(),
        llm_client: Arc::new(DisabledLlmClient::new_recorded("none".to_owned(), "no model in this check".to_owned(), recorder())),
        capability_registry: Arc::new(CapabilityRegistry::new()),
        session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
    };

    let system = WriteContext::system(None);
    let space = store.database.create_workspace(&system, NewWorkspace { name: "one".to_owned() }).await.unwrap().id;
    let hash = hex::encode(Sha256::digest(channel.as_bytes()));
    let rights = ["fs.read".to_owned(), "fs.write".to_owned()];
    let sign_in = |name: &'static str, kind: &'static str| {
        let (surreal, rights, hash) = (&store.surreal, &rights, &hash);
        let hour = Duration::from_secs(3600);
        async move {
            surreal
                .provision_principal("account", name, kind, name, "Operator", rights, "space", Some(hash), hour)
                .await
                .unwrap()
        }
    };
    let owner = sign_in("owner", "human_account").await;
    let robot = sign_in("robot", "local_model").await;
    let other = sign_in("other", "local_model").await;
    let resource = store.surreal.register_workspace_resource(&owner.identity, &space).await.unwrap().resource_id;
    for who in [&owner, &robot] {
        let spec = ResourceGrantSpec {
            principal_id: who.identity.principal_id.clone(),
            resource_id: resource.clone(),
            actions: vec![ResourceAction::Read, ResourceAction::Create, ResourceAction::Update],
            capability_ids: rights.to_vec(),
            expires_at: None,
            delegation_chain: Vec::new(),
        };
        store.surreal.grant_resource(&who.identity.account_id, &who.identity.access_space_id, spec).await.unwrap();
    }

    let routes = account_settings::routes(state.clone())
        .merge(preferences::routes(state.clone()))
        .merge(workspaces::routes(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let caller = |who: &ProvisionedPrincipal| Caller {
        address: address.clone(),
        channel: channel.clone(),
        session: who.session.token.clone(),
    };
    let (person, model, second) = (caller(&owner), caller(&robot), caller(&other));

    // Every way to change a setting, for a model and for the person.
    let workspace = format!("workspaces/{space}/settings");
    let preference = format!("workspaces/{space}/preferences/view-defaults.editor.tab-size");
    let of_workspace = json!({
        "schema_id": "hsk.workspace_settings_state@1",
        "theme": "dark",
        "custom_theme_tokens": {},
        "keybindings": {"app.quick_switcher.open": "Mod-o", "app.command_palette.open": "Mod-p"},
        "settings": {"view_mode": "SFW", "swarm_board_default_open": false},
        "shortcuts": "[]",
    });
    let mine = json!({"document": {"mine": 1}, "revision": 0});
    for (method, path, body) in [
        (Method::PUT, "account/settings", mine.clone()),
        (Method::PUT, &workspace, json!({"settings_state": of_workspace})),
        (Method::PUT, &preference, json!({"value": 2})),
        (Method::POST, &format!("{preference}/reset"), json!({})),
    ] {
        let (status, refused) = model.send(method.clone(), path, body.clone()).await;
        assert_eq!(status, 403, "{path}: {refused}");
        let (status, done) = person.send(method, path, body).await;
        assert_eq!(status, 200, "{path}: {done}");
    }
    assert_eq!(model.get("account/settings").await.0, 403);
    assert_eq!(model.get(&preference).await.0, 200);
    assert_eq!(person.send(Method::PUT, "account/settings", mine).await.0, 409);

    // A proposal changes nothing, and only the person takes it away.
    let wish = json!({"change": {"key": "editor.tabSize", "value": 2}, "reason": "The project uses two."});
    let (status, proposed) = model.send(Method::POST, "account/settings/proposals", wish).await;
    assert_eq!(status, 201, "{proposed}");
    let kept = person.get("account/settings").await.1;
    assert_eq!(kept, json!({"document": {"mine": 1}, "revision": 1}));
    let list = person.get("account/settings/proposals").await.1;
    assert_eq!((&list["proposals"][0]["id"], &list["proposals"][0]["by"]), (&proposed["id"], &json!("robot")), "{list}");
    assert_eq!(model.get("account/settings/proposals").await.1, list);
    assert_eq!(second.get("account/settings/proposals").await.1, json!({"proposals": []}));
    let one = format!("account/settings/proposals/{}", proposed["id"].as_str().unwrap());
    assert_eq!(model.send(Method::DELETE, &one, Value::Null).await.0, 403);
    assert_eq!(person.send(Method::DELETE, &one, Value::Null).await.0, 204);
    assert_eq!(person.get("account/settings/proposals").await.1, json!({"proposals": []}));
    store.surreal.shutdown().await.unwrap();
}
