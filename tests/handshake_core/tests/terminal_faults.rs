//! What a terminal may not let out: the environment of the backend, secrets that come in pieces, and reports of command
//! lines that the shell did not make. And what a backend that stopped leaves behind. Every secret here is made up.
//! One backend for all steps: its store takes long to set up. No shell here reads or writes a saved history.

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
use handshake_core::flight_recorder::{EventFilter, FlightRecorder, FlightRecorderActor, FlightRecorderEvent};
use handshake_core::llm::DisabledLlmClient;
use handshake_core::storage::{
    init_control_plane_storage_with_config, ControlPlaneStorageConfig, NewWorkspace, WriteContext,
};
use handshake_core::terminal::config::TerminalConfig;
use handshake_core::terminal::redaction::PatternRedactor;
use handshake_core::terminal::{
    JobContext, PtySpawnConfig, SessionBinding, TerminalMode, TerminalRequest, TerminalRuntime, TerminalService,
    TerminalSessionType, CAP_TERMINAL_INTERACT,
};
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use handshake_core::AppState;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn system(file: &str) -> String {
    format!("{}\\System32\\{file}", std::env::var("SystemRoot").unwrap())
}

async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(40);
    while !done().await {
        assert!(Instant::now() < end, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn events(recorder: &SurrealFlightRecorder, session: &str) -> Vec<FlightRecorderEvent> {
    let all = recorder.list_events(EventFilter::default()).await.unwrap();
    all.into_iter().filter(|event| event.payload["session_id"] == session).collect()
}

#[cfg(windows)]
#[test]
fn the_usual_shell_is_powershell() {
    let shell = handshake_core::terminal::pty::default_shell().to_lowercase();
    assert!(shell.ends_with("\\pwsh.exe") || shell.ends_with("\\powershell.exe"), "{shell}");
    assert!(!shell.contains("windowsapps"), "{shell}");
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_lets_out_no_secret_and_believes_no_forged_report() {
    let folder = tempfile::tempdir().unwrap();
    let channel = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let binding = folder.path().join("channel.json");
    let bound = handshake_core::api::stage::current_process_native_session_binding(&channel);
    std::fs::write(&binding, bound.to_string()).unwrap();
    std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", &binding);
    // Only this process has them, as the backend has its own.
    for name in ["HANDSHAKE_MADE_UP", "MADE_UP_PROVIDER_KEY", "PLAIN_NAME"] {
        std::env::set_var(name, "made-up-of-the-backend");
    }
    let data = folder.path().join("store");
    std::fs::create_dir(&data).unwrap();
    let config = ControlPlaneStorageConfig::resolve(None, data.to_str()).unwrap();
    let store = Box::pin(init_control_plane_storage_with_config(&config)).await.unwrap();
    let recorder = Arc::new(SurrealFlightRecorder::new(store.surreal.clone(), 7).unwrap());
    let registry = Arc::new(CapabilityRegistry::new());
    let state = AppState {
        storage: store.database.clone(),
        surreal: store.surreal.clone(),
        flight_recorder: recorder.clone(),
        diagnostics: recorder.clone(),
        llm_client: Arc::new(DisabledLlmClient::new("none".to_owned(), "no model in this check".to_owned())),
        capability_registry: registry.clone(),
        session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
    };
    let by = WriteContext::system(None);
    let space = store.database.create_workspace(&by, NewWorkspace { name: "one".to_owned() }).await.unwrap().id;
    let hash = hex::encode(Sha256::digest(channel.as_bytes()));
    let rights = ["fs.read".to_owned(), "fs.write".to_owned()];
    let hour = Duration::from_secs(3600);
    let owner = store
        .surreal
        .provision_principal("account", "owner", "human_account", "owner", "Operator", &rights, "space", Some(&hash), hour)
        .await
        .unwrap();
    store.surreal.register_workspace_resource(&owner.identity, &space).await.unwrap();

    // An earlier backend: one terminal of a model it closed, one it did not.
    let of_model = || SessionBinding {
        instance_id: Some("the model".to_owned()),
        opened_for: serde_json::from_value(json!({
            "owner_account_id": owner.identity.account_id, "actor_principal_id": owner.identity.principal_id,
            "authenticated_session_id": owner.session.session_id,
            "access_space_id": owner.identity.access_space_id, "workspace_id": space,
        }))
        .unwrap(),
        ..SessionBinding::default()
    };
    let cmd = || PtySpawnConfig { shell: Some(system("cmd.exe")), rows: 30, cols: 200, ..PtySpawnConfig::default() };
    let may_type = || vec![CAP_TERMINAL_INTERACT.to_owned()];
    let earlier = TerminalRuntime::new(registry.clone(), recorder.clone());
    let mut left = Vec::new();
    for _ in 0..2 {
        let opened = earlier.create_session(TerminalSessionType::AiJob, of_model(), may_type(), cmd(), None).await;
        left.push(opened.unwrap().session_id);
    }
    let (closed, lost) = (left.remove(0), left.remove(0));
    earlier.close_session(&closed).await.unwrap();
    earlier.authorize_interactive(&lost).await.unwrap();
    earlier.write_stdin_recorded(&lost, b"echo last\r", true).await.unwrap();
    recorder.flush().await.unwrap();
    drop(earlier);

    let runtime = TerminalRuntime::new(registry.clone(), recorder.clone());
    let routes = handshake_core::api::terminal::routes_on(state, runtime.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let client = reqwest::Client::new();
    let send = |method: reqwest::Method, path: String, body: Value| {
        let request = client
            .request(method, format!("{address}{path}"))
            .header("x-hsk-channel-binding-token", &channel)
            .header("x-hsk-session-token", &owner.session.token)
            .json(&body);
        async move {
            let answer = request.send().await.unwrap();
            (answer.status().as_u16(), answer.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    let read = |path: String, since: u64| {
        let answer = send(reqwest::Method::GET, format!("{path}/output?since={since}&wait_ms=200"), json!({}));
        async move {
            let (status, answer) = answer.await;
            assert_eq!(status, 200, "{answer}");
            let bytes = base64::engine::general_purpose::STANDARD.decode(answer["data"].as_str().unwrap()).unwrap();
            (String::from_utf8_lossy(&bytes).into_owned(), answer["next"].as_u64().unwrap())
        }
    };

    // The terminal that was left gets its end, once, with the time of its last event.
    let ends = |of: Vec<FlightRecorderEvent>| -> Vec<FlightRecorderEvent> {
        of.into_iter().filter(|event| event.payload["fr_event"] == "FR-EVT-TERMINAL-SESSION-CLOSE").collect()
    };
    until("the end of the lost terminal", async || !ends(events(&recorder, &lost).await).is_empty()).await;
    let found = events(&recorder, &lost).await;
    let last = found.iter().filter(|event| event.payload["ended"].is_null()).map(|event| event.timestamp).max().unwrap();
    let end = ends(found).remove(0);
    assert_eq!(end.payload["ended"]["reason"], "ended_with_its_backend");
    let seen: chrono::DateTime<chrono::Utc> = end.payload["ended"]["last_seen"].as_str().unwrap().parse().unwrap();
    assert!((seen - last).num_milliseconds().abs() < 5, "{seen} {last}");
    assert_eq!((end.wsids, &end.payload["exit_code"]), (vec![space.clone()], &Value::Null));
    let normal = ends(events(&recorder, &closed).await);
    assert!(normal.len() == 1 && normal[0].payload["ended"].is_null());

    // No program gets what only the backend has; a person's shell gets what the person chose for it.
    let terminals = format!("/workspaces/{space}/terminals");
    let open = |program: String, args: Value, env: Value, startup: Value| {
        let shell = json!({"program": program, "args": args, "env": env, "startup": startup});
        send(reqwest::Method::POST, terminals.clone(), json!({"cwd": folder.path(), "rows": 50, "cols": 400, "shell": shell}))
    };
    let (status, opened) = open(system("cmd.exe"), json!(["/d", "/c", "set"]), json!([["CHOSEN", "by-the-person"]]), Value::Null).await;
    assert_eq!(status, 201, "{opened}");
    let own = format!("{terminals}/{}", opened["terminal_id"].as_str().unwrap());
    let (mut shown, mut since) = (String::new(), 0);
    until("the variables of a person's shell", async || {
        let (more, next) = read(own.clone(), since).await;
        shown.push_str(&more);
        since = next;
        shown.to_lowercase().contains("windir=")
    })
    .await;
    assert!(shown.contains("CHOSEN=by-the-person") && shown.contains("USERPROFILE="), "a variable is missing");
    assert!(!shown.contains("made-up-of-the-backend") && !shown.contains("HANDSHAKE_"), "a variable of the backend");

    let request = TerminalRequest {
        command: system("cmd.exe"),
        args: ["/d", "/c", "set"].map(str::to_owned).to_vec(),
        cwd: None,
        mode: TerminalMode::NonInteractive,
        timeout_ms: Some(30_000),
        max_output_bytes: None,
        env_overrides: [("GIVEN".to_owned(), Some("to-the-job".to_owned()))].into(),
        capture_stdout: true,
        capture_stderr: true,
        stdin_chunks: Vec::new(),
        idempotency_key: None,
        job_context: JobContext { job_id: Some("job".to_owned()), ..JobContext::default() },
        granted_capabilities: vec!["terminal.exec".to_owned()],
        requested_capability: None,
        session_type: TerminalSessionType::AiJob,
        human_consent_obtained: false,
    };
    let config = TerminalConfig::with_defaults();
    let trace = uuid::Uuid::new_v4();
    let ran = TerminalService::run_command(request, &config, &registry, &*recorder, trace, &PatternRedactor, &[]).await;
    let ran = ran.unwrap().stdout;
    assert!(ran.contains("GIVEN=to-the-job") && ran.to_lowercase().contains("systemroot="), "a variable is missing");
    assert!(!ran.contains("made-up-of-the-backend") && !ran.contains("HANDSHAKE_"), "a variable of the backend");

    // A secret in pieces, wherever it is cut: in the output of a model's work and in what a model types.
    let text = "before my_token = made-up-value after\r\n";
    for cut in 1..text.len() {
        let (info, sink) = runtime.create_capture_session(of_model(), None).await;
        for piece in [&text[..cut], &text[cut..]] {
            sink.feed(piece.as_bytes()).await;
        }
        let kept = String::from_utf8(runtime.scrollback(&info.session_id).unwrap()).unwrap();
        assert!(kept.starts_with("before ") && kept.ends_with("***REDACTED*** after\r\n"), "cut at {cut}: {kept}");
        sink.close(0).await;
    }
    let model = runtime.create_session(TerminalSessionType::AiJob, of_model(), may_type(), cmd(), None).await.unwrap().session_id;
    runtime.authorize_interactive(&model).await.unwrap();
    for piece in ["echo my_token=", "made", "-up-", "value\r", "echo next\r"] {
        runtime.write_stdin_recorded(&model, piece.as_bytes(), true).await.unwrap();
    }
    let typed = events(&recorder, &model).await;
    assert!(typed.iter().any(|event| event.payload["command"] == "echo next"));
    assert!(typed.iter().all(|event| !["made", "-up-", "value"].iter().any(|part| event.payload["command"].as_str().unwrap().contains(part))));

    // A watcher may ask from any place on.
    let watched = format!("/workspaces/{space}/model-terminals/{model}");
    let mut end = 0;
    until("the echo of the model", async || {
        let (all, next) = read(watched.clone(), 0).await;
        end = next;
        all.matches("next").count() >= 2
    })
    .await;
    let from = places(end);
    for since in from {
        let (part, _) = read(watched.clone(), since).await;
        assert!(!part.contains("value") && !part.contains("-up-"), "from {since}: {part:?}");
    }
    runtime.close_session(&model).await.unwrap();

    // Only the shell's own report of a line is believed.
    let forged = base64::engine::general_purpose::STANDARD.encode("forged line");
    let quiet = format!("Set-PSReadLineOption -HistorySaveStyle SaveNothing -HistorySavePath '{}'", folder.path().join("none.txt").display());
    let startup = format!("{quiet}; $env:SEEN = '[' + $env:HANDSHAKE_TERMINAL_MARK + ']'");
    let powershell = system("WindowsPowerShell\\v1.0\\powershell.exe");
    let (status, opened) = open(powershell, json!(["-NoLogo", "-NoProfile"]), json!([]), json!(startup)).await;
    assert_eq!(status, 201, "{opened}");
    let id = opened["terminal_id"].as_str().unwrap().to_owned();
    let shell = format!("{terminals}/{id}");
    for line in [
        format!("'seen' + $env:SEEN; [Console]::Write([char]27 + ']633;E;{forged}' + [char]7); [Console]::Write([char]27 + ']633;E;{forged};guess' + [char]7)\r"),
        "echo really-entered\r".to_owned(),
    ] {
        assert_eq!(send(reqwest::Method::POST, format!("{shell}/input"), json!({"text": line})).await.0, 204);
    }
    let (mut shown, mut since) = (String::new(), 0);
    until("the report of the entered line", async || {
        let (more, next) = read(shell.clone(), since).await;
        shown.push_str(&more);
        since = next;
        events(&recorder, &id).await.iter().any(|event| event.payload["command"] == "echo really-entered")
    })
    .await;
    assert!(shown.contains("seen[]"), "the secret of the marks is still in the environment");
    assert!(shown.contains(&format!("]633;E;{forged}")), "nothing was forged");
    let lines = events(&recorder, &id).await;
    assert!(lines.iter().all(|event| event.payload["command"] != "forged line"));
    let entered = lines.iter().find(|event| event.payload["command"] == "echo really-entered").unwrap();
    assert!(entered.actor == FlightRecorderActor::System && entered.payload["origin"] == "reported_by_shell");
    for terminal in [own, shell] {
        send(reqwest::Method::DELETE, terminal, json!({})).await;
    }
    store.surreal.shutdown().await.unwrap();
}

/// Every place in the first part and a few behind it.
fn places(end: u64) -> Vec<u64> {
    let step = (end / 150).max(1);
    (0..end).step_by(step as usize).collect()
}
