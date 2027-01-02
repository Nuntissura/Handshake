//! The terminal of a person with the shell they chose, and that of a model which a person watches and takes over.
//! One backend for all steps: its store takes long to set up. No shell here reads or writes a saved history.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
use handshake_core::flight_recorder::{EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError};
use handshake_core::llm::DisabledLlmClient;
use handshake_core::storage::surreal::resource_authority::{ProvisionedPrincipal, ResourceAction, ResourceGrantSpec};
use handshake_core::storage::{
    init_control_plane_storage_with_config, ControlPlaneStorageConfig, NewWorkspace, WriteContext,
};
use handshake_core::terminal::{PtySpawnConfig, SessionBinding, TerminalRuntime, TerminalSessionType, CAP_TERMINAL_INTERACT};
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use handshake_core::AppState;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The recorder of the backend, which a check can make fail.
struct Recorder {
    real: SurrealFlightRecorder,
    fails: AtomicBool,
}

#[async_trait::async_trait]
impl FlightRecorder for Recorder {
    async fn record_event(&self, event: FlightRecorderEvent) -> Result<(), RecorderError> {
        if self.fails.load(Ordering::SeqCst) {
            return Err(RecorderError::SinkError("made to fail".to_owned()));
        }
        self.real.record_event(event).await
    }

    fn recorder_store(&self) -> Option<SurrealFlightRecorder> {
        Some(self.real.clone())
    }

    async fn enforce_retention(&self) -> Result<u64, RecorderError> {
        self.real.enforce_retention().await
    }

    async fn list_events(&self, filter: EventFilter) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.real.list_events(filter).await
    }
}

struct Person {
    address: String,
    channel: String,
    session: String,
    client: reqwest::Client,
}

impl Person {
    async fn send(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.address))
            .header("x-hsk-channel-binding-token", &self.channel)
            .header("x-hsk-session-token", &self.session);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let answer = request.send().await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.send(reqwest::Method::GET, path, None).await
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.send(reqwest::Method::POST, path, Some(body)).await
    }

    /// Reads a terminal until it shows `part`.
    async fn sees(&self, terminal: &str, part: &str) {
        let (mut shown, mut since) = (String::new(), 0);
        let end = Instant::now() + Duration::from_secs(40);
        while Instant::now() < end {
            let (status, answer) = self.get(&format!("{terminal}/output?since={since}&wait_ms=500")).await;
            assert_eq!(status, 200, "{answer}");
            let bytes = base64::engine::general_purpose::STANDARD.decode(answer["data"].as_str().unwrap()).unwrap();
            shown.push_str(&String::from_utf8_lossy(&bytes));
            since = answer["next"].as_u64().unwrap();
            if shown.contains(part) {
                return;
            }
        }
        panic!("{part} never appeared in {shown:?}");
    }
}

fn system(file: &str) -> String {
    format!("{}\\System32\\{file}", std::env::var("SystemRoot").unwrap())
}

fn kind(answer: &(u16, Value)) -> (u16, &str) {
    (answer.0, answer.1["error"].as_str().unwrap_or_default())
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn only_the_holder_types_and_every_change_of_hands_is_recorded() {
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
    let recorder =
        Arc::new(Recorder { real: SurrealFlightRecorder::new(store.surreal.clone(), 7).unwrap(), fails: false.into() });
    let registry = Arc::new(CapabilityRegistry::new());
    let state = AppState {
        storage: store.database.clone(),
        surreal: store.surreal.clone(),
        flight_recorder: recorder.clone(),
        diagnostics: Arc::new(SurrealFlightRecorder::new(store.surreal.clone(), 7).unwrap()),
        llm_client: Arc::new(DisabledLlmClient::new("none".to_owned(), "no model in this check".to_owned())),
        capability_registry: registry.clone(),
        session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
    };

    let by = WriteContext::system(None);
    let space = store.database.create_workspace(&by, NewWorkspace { name: "one".to_owned() }).await.unwrap().id;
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
    let reader = sign_in("reader", "human_account").await;
    let robot = sign_in("robot", "local_model").await;
    let resource = store.surreal.register_workspace_resource(&owner.identity, &space).await.unwrap().resource_id;
    let grant = |who: &ProvisionedPrincipal, actions: &[ResourceAction], rights: &[&str]| {
        let spec = ResourceGrantSpec {
            principal_id: who.identity.principal_id.clone(),
            resource_id: resource.clone(),
            actions: actions.to_vec(),
            capability_ids: rights.iter().map(|right| (*right).to_owned()).collect(),
            expires_at: None,
            delegation_chain: Vec::new(),
        };
        let (surreal, identity) = (store.surreal.clone(), who.identity.clone());
        async move { surreal.grant_resource(&identity.account_id, &identity.access_space_id, spec).await.unwrap().grant_id }
    };
    let all = [ResourceAction::Read, ResourceAction::Create];
    let write = grant(&owner, &all, &["fs.read", "fs.write"]).await;
    grant(&robot, &all, &["fs.read", "fs.write"]).await;
    grant(&reader, &[ResourceAction::Read], &["fs.read"]).await;

    let runtime = TerminalRuntime::new(registry, recorder.clone());
    let routes = handshake_core::api::terminal::routes_on(state, runtime.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let person = |who: &ProvisionedPrincipal| Person {
        address: address.clone(),
        channel: channel.clone(),
        session: who.session.token.clone(),
        client: reqwest::Client::new(),
    };
    let (writes, reads, model) = (person(&owner), person(&reader), person(&robot));

    // The shell a person chose, with its own variable; never for a model, and never with a variable of the system.
    let terminals = format!("/workspaces/{space}/terminals");
    let open = |program: &str, env: Value| {
        json!({"cwd": folder.path(), "rows": 30, "cols": 200,
               "shell": {"program": program, "args": [], "env": env, "startup": null}})
    };
    let cmd = system("cmd.exe");
    let chosen = open(&cmd, json!([["CHOSEN", "by-the-person"]]));
    assert_eq!(model.post(&terminals, chosen.clone()).await.0, 403);
    assert_eq!(reads.post(&terminals, chosen.clone()).await.0, 403);
    for refused in [
        open("cmd.exe", json!([])),
        open(&system("drivers\\etc\\hosts"), json!([])),
        open(&cmd, json!([["ComSpec", "C:\\other.exe"]])),
        open(&cmd, json!([["HANDSHAKE_DATA_DIR", "C:\\other"]])),
    ] {
        assert_eq!(kind(&writes.post(&terminals, refused).await), (400, "shell_not_allowed"));
    }
    let (status, opened) = writes.post(&terminals, chosen).await;
    assert_eq!((status, opened["program"].as_str()), (201, Some(cmd.as_str())), "{opened}");
    let own = format!("{terminals}/{}", opened["terminal_id"].as_str().unwrap());
    writes.post(&format!("{own}/input"), json!({"text": "echo [%CHOSEN%]\r"})).await;
    writes.sees(&own, "[by-the-person]").await;
    assert_eq!(writes.send(reqwest::Method::DELETE, &own, None).await.0, 204);

    // A model works in a terminal of this workspace.
    let session = runtime
        .create_session(
            TerminalSessionType::AiJob,
            SessionBinding {
                instance_id: Some("the model".to_owned()),
                opened_for: serde_json::from_value(json!({
                    "owner_account_id": owner.identity.account_id, "actor_principal_id": owner.identity.principal_id,
                    "authenticated_session_id": owner.session.session_id,
                    "access_space_id": owner.identity.access_space_id, "workspace_id": space,
                }))
                .unwrap(),
                ..SessionBinding::default()
            },
            vec![CAP_TERMINAL_INTERACT.to_owned()],
            PtySpawnConfig { shell: Some(cmd), rows: 30, cols: 200, ..PtySpawnConfig::default() },
            Some("build".to_owned()),
        )
        .await
        .unwrap()
        .session_id;
    runtime.authorize_interactive(&session).await.unwrap();
    let list = format!("/workspaces/{space}/model-terminals");
    let one = format!("{list}/{session}");
    let hands = |answer: Value| (answer["hands"]["holder"].clone(), answer["hands"]["turn"].as_u64().unwrap());

    assert_eq!(model.get(&list).await.0, 403);
    assert_eq!(person(&owner).get("/workspaces/other/model-terminals").await.0, 403);
    let seen = reads.get(&list).await.1["terminals"][0].clone();
    assert_eq!(seen["rights"], json!({"watch": true, "take_over": false}));
    assert_eq!((seen["model"].as_str(), hands(seen.clone())), (Some("the model"), (json!("model"), 1)));
    runtime.write_stdin_recorded(&session, b"echo first-%OS%\r", true).await.unwrap();
    reads.sees(&one, "first-Windows_NT").await;

    // Without the right, with an old turn or without a record nobody gets it.
    assert_eq!(reads.post(&format!("{one}/take-over"), json!({"turn": 1})).await.0, 403);
    assert_eq!(kind(&writes.post(&format!("{one}/take-over"), json!({"turn": 0})).await), (409, "not_your_turn"));
    assert_eq!(kind(&writes.post(&format!("{one}/input"), json!({"turn": 1, "text": "x"})).await), (409, "not_your_turn"));
    recorder.fails.store(true, Ordering::SeqCst);
    assert_eq!(writes.post(&format!("{one}/take-over"), json!({"turn": 1})).await.0, 500);
    recorder.fails.store(false, Ordering::SeqCst);
    runtime.write_stdin(&session, b"echo second-%OS%\r", true).unwrap();
    reads.sees(&one, "second-Windows_NT").await;

    // While the person has it, the model cannot type; the person types only in this turn.
    let (status, taken) = writes.post(&format!("{one}/take-over"), json!({"turn": 1})).await;
    assert_eq!((status, hands(taken.clone())), (200, (json!("you"), 2)));
    let took = taken["hands"]["record"].as_str().unwrap().to_owned();
    assert!(runtime.write_stdin(&session, b"echo by-model\r", true).is_err());
    assert!(runtime.write_stdin(&session, b"echo by-nobody\r", false).is_err());
    assert_eq!(writes.post(&format!("{one}/input"), json!({"turn": 1, "text": "x"})).await.0, 409);
    assert_eq!(writes.post(&format!("{one}/input"), json!({"turn": 2, "text": "echo third-%OS%\r"})).await.0, 204);
    writes.sees(&one, "third-Windows_NT").await;
    let others = reads.get(&list).await.1["terminals"][0].clone();
    assert_eq!(others["hands"]["holder"], json!({"person": "another sign-in of this account"}));
    assert_eq!(reads.post(&format!("{one}/give-back"), json!({"turn": 2})).await.0, 404);

    let (status, given) = writes.post(&format!("{one}/give-back"), json!({"turn": 2})).await;
    assert_eq!((status, hands(given.clone())), (200, (json!("model"), 3)));
    assert_eq!(writes.post(&format!("{one}/input"), json!({"turn": 2, "text": "late"})).await.0, 409);
    runtime.write_stdin(&session, b"echo fourth-%OS%\r", true).unwrap();
    writes.sees(&one, "fourth-Windows_NT").await;

    // Who loses the right, or signs out, loses the terminal.
    let returns = |reason: &'static str| {
        let (reads, one) = (&reads, &one);
        async move {
            let end = Instant::now() + Duration::from_secs(30);
            loop {
                let answer = reads.get(&format!("{one}/output?since=0")).await.1;
                if answer["hands"]["holder"] == "model" {
                    return answer["hands"]["record"].as_str().unwrap().to_owned();
                }
                assert!(Instant::now() < end, "the model never got its terminal back: {reason}");
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
    };
    assert_eq!(writes.post(&format!("{one}/take-over"), json!({"turn": 3})).await.0, 200);
    store.surreal.revoke_grant(&write).await.unwrap();
    let withdrawn = returns("right withdrawn").await;
    assert_eq!(writes.post(&format!("{one}/take-over"), json!({"turn": 5})).await.0, 404);
    grant(&owner, &all, &["fs.read", "fs.write"]).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(writes.post(&format!("{one}/take-over"), json!({"turn": 5})).await.0, 200);
    store.surreal.revoke_session(&owner.session.session_id).await.unwrap();
    let signed_out = returns("signed out").await;
    assert_eq!(writes.get(&format!("{one}/output?since=0")).await.0, 403);
    runtime.close_session(&session).await.unwrap();

    // Every change is in the store, with who and why, and without what was typed.
    for (record, command, reason) in [
        (&took, "<hands-taken-over>", "taken_over"),
        (&given["hands"]["record"].as_str().unwrap().to_owned(), "<hands-given-back>", "given_back"),
        (&withdrawn, "<hands-given-back>", "right_withdrawn"),
        (&signed_out, "<hands-given-back>", "signed_out"),
    ] {
        let id: uuid::Uuid = record.parse().unwrap();
        let filter = EventFilter { event_id: Some(id), ..EventFilter::default() };
        let event = recorder.list_events(filter).await.unwrap().remove(0);
        assert_eq!(event.wsids, [space.clone()]);
        assert_eq!((event.payload["command"].as_str(), event.payload["hands"]["reason"].as_str()), (Some(command), Some(reason)));
        assert_eq!(event.payload["hands"]["person_principal_id"], json!(owner.identity.principal_id));
        assert!(!event.payload.to_string().contains("third"));
    }
    store.surreal.shutdown().await.unwrap();
}
