//! Which folders source control reaches, who can change them and who can lose work, with real repositories.
//! One backend for all steps: its store takes long to set up.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use handshake_core::api::{opened_folders, source_control};
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
use handshake_core::llm::DisabledLlmClient;
use handshake_core::storage::surreal::resource_authority::{ProvisionedPrincipal, ResourceAction, ResourceGrantSpec};
use handshake_core::storage::{
    init_control_plane_storage_with_config, ControlPlaneStorageConfig, NewWorkspace, WriteContext,
};
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use handshake_core::AppState;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

struct Caller {
    address: String,
    channel: String,
    session: String,
    client: reqwest::Client,
}

impl Caller {
    /// Every caller says that it is a person. Only the login may decide that.
    async fn send(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut request = self
            .client
            .request(method, format!("{}/{path}", self.address))
            .header("x-hsk-channel-binding-token", &self.channel)
            .header("x-hsk-session-token", &self.session)
            .header("x-hsk-actor-kind", "human")
            .header("x-hsk-actor-id", "forged");
        if let Some(body) = body {
            request = request.json(&body);
        }
        let answer = request.send().await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.send(reqwest::Method::GET, path, None).await
    }

    async fn put(&self, path: &str, body: Value) -> (u16, Value) {
        self.send(reqwest::Method::PUT, path, Some(body)).await
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.send(reqwest::Method::POST, &format!("source-control/{path}"), Some(body)).await
    }

    async fn status(&self, root: &Path) -> (u16, Value) {
        self.post("read", json!({"root": root, "read": {"ask": "status"}})).await
    }
}

fn kind(answer: &(u16, Value)) -> (u16, &str) {
    (answer.0, answer.1["kind"].as_str().unwrap_or_default())
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git").arg("-C").arg(root).args(args).output().unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

fn make(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    for (name, value) in
        [("user.name", "Check"), ("user.email", "check@example.invalid"), ("core.autocrlf", "false"), ("commit.gpgsign", "false")]
    {
        git(root, &["config", name, value]);
    }
    std::fs::write(root.join("file.txt"), "first\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "first"]);
}

#[cfg(windows)]
#[test]
fn only_opened_folders_are_reached_and_only_a_person_loses_work() {
    // The stack of the product: the store needs more than the usual one.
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
    let reader = sign_in("reader", "human_account").await;
    let robot = sign_in("robot", "local_model").await;
    let resource = store.surreal.register_workspace_resource(&owner.identity, &space).await.unwrap().resource_id;
    for (who, actions, rights) in [
        (&owner, vec![ResourceAction::Read, ResourceAction::Update], vec!["fs.read", "fs.write"]),
        (&robot, vec![ResourceAction::Read, ResourceAction::Update], vec!["fs.read", "fs.write"]),
        (&reader, vec![ResourceAction::Read], vec!["fs.read"]),
    ] {
        let spec = ResourceGrantSpec {
            principal_id: who.identity.principal_id.clone(),
            resource_id: resource.clone(),
            actions,
            capability_ids: rights.into_iter().map(str::to_owned).collect(),
            expires_at: None,
            delegation_chain: Vec::new(),
        };
        store.surreal.grant_resource(&who.identity.account_id, &who.identity.access_space_id, spec).await.unwrap();
    }

    let routes = source_control::routes(state.clone()).merge(opened_folders::routes(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/workspaces/{space}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let caller = |who: &ProvisionedPrincipal| Caller {
        address: address.clone(),
        channel: channel.clone(),
        session: who.session.token.clone(),
        client: reqwest::Client::new(),
    };
    let (person, reads, model) = (caller(&owner), caller(&reader), caller(&robot));

    let opened = folder.path().join("opened");
    let (repo, other) = (opened.join("repo"), folder.path().join("other").join("repo"));
    make(&repo);
    make(&other);

    // Only a person opens a folder, and only from the list as it is now.
    let list = |trusted: bool, revision: &Value| json!({"folders": [{"path": opened, "trusted": trusted}], "revision": revision});
    let (status, empty) = person.get("opened-folders").await;
    assert_eq!((status, &empty["folders"]), (200, &json!([])), "{empty}");
    assert_eq!(kind(&person.status(&repo).await), (409, "refused"));
    for refused in [&reads, &model] {
        assert_eq!(refused.put("opened-folders", list(true, &empty["revision"])).await.0, 403);
    }
    let (status, looked) = person.put("opened-folders", list(false, &empty["revision"])).await;
    assert_eq!(status, 200, "{looked}");
    assert_eq!(person.put("opened-folders", list(true, &empty["revision"])).await.0, 409);
    assert_eq!(model.get("opened-folders").await.1, looked);

    // No way leads out of it: "..", a link, a .git file, borrowed history, a linked worktree.
    let link = opened.join("link");
    let made = Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(other.parent().unwrap()).output().unwrap();
    assert!(made.status.success());
    let pointing = opened.join("pointing");
    std::fs::create_dir(&pointing).unwrap();
    std::fs::write(pointing.join(".git"), format!("gitdir: {}", other.join(".git").display())).unwrap();
    let borrowing = opened.join("borrowing");
    git(&opened, &["clone", "-q", "--shared", other.to_str().unwrap(), "borrowing"]);
    let linked = opened.join("linked");
    git(&other, &["worktree", "add", "-q", linked.to_str().unwrap()]);
    for root in [other.clone(), opened.join("..").join("other").join("repo"), link.join("repo"), pointing, borrowing, linked] {
        for who in [&person, &reads, &model] {
            let answer = who.status(&root).await;
            assert_eq!(kind(&answer), (409, "refused"), "{}: {}", root.display(), answer.1);
        }
    }
    let found = person.get("source-control/repositories").await.1;
    assert!(!found.to_string().contains("other"), "{found}");

    // Without trust it can be read, and nothing else.
    std::fs::write(repo.join("file.txt"), "changed\n").unwrap();
    let (status, answer) = reads.status(&repo).await;
    assert_eq!((status, answer["data"]["entries"][0]["path"].as_str()), (200, Some("file.txt")), "{answer}");
    let stage = json!({"root": repo, "change": {"change": "stage", "paths": ["file.txt"]}});
    assert_eq!(kind(&person.post("change", stage.clone()).await), (409, "not_trusted"));
    let (status, trusted) = person.put("opened-folders", list(true, &looked["revision"])).await;
    assert_eq!(status, 200, "{trusted}");

    // A model stages and commits. What loses work, and where work goes, is for a person.
    assert_eq!(reads.post("change", stage.clone()).await.0, 403);
    let (status, staged) = model.post("change", stage).await;
    assert_eq!(status, 200, "{staged}");
    let commit = json!({"root": repo, "change": {"change": "commit", "message": "second"}});
    assert_eq!(model.post("change", commit).await.0, 200);
    std::fs::write(repo.join("file.txt"), "work\n").unwrap();
    let risk = json!({"risk": "discard", "paths": ["file.txt"]});
    let (status, loss) = model.post("risk/prepare", json!({"root": repo, "risk": risk})).await;
    assert_eq!((status, loss["total"].as_u64()), (200, Some(1)), "{loss}");
    let yes = |seen: &Value| json!({"root": repo, "risk": risk, "seen": seen, "confirmed": true});
    let remote = |change: &str| {
        let url = other.join(".git");
        json!({"root": repo, "change": {"change": change, "name": "origin", "url": url}})
    };
    let clone = json!({"parent": opened, "name": "copy", "url": other, "run": "copying"});
    for (route, body) in [
        ("risk/perform", yes(&loss["seen"])),
        ("change", remote("add_remote")),
        ("change", remote("set_remote_url")),
        ("clone", clone.clone()),
    ] {
        assert_eq!(model.post(route, body).await.0, 403, "{route}");
    }
    let outside = folder.path().join("outside");
    let worktree = json!({"root": repo, "change": {"change": "add_worktree", "path": outside, "branch": "next", "new_from": "main"}});
    assert_eq!(kind(&model.post("change", worktree).await), (409, "refused"));
    assert!(!outside.exists());
    assert_eq!(kind(&person.post("init", json!({"root": outside})).await), (409, "refused"));
    assert_eq!(std::fs::read_to_string(repo.join("file.txt")).unwrap(), "work\n");

    // The person says yes to exactly this loss, not to one that grew since.
    std::fs::write(repo.join("file.txt"), "work\nmore work\n").unwrap();
    assert_eq!(kind(&person.post("risk/perform", yes(&loss["seen"])).await), (409, "changed"));
    let loss = person.post("risk/prepare", json!({"root": repo, "risk": risk})).await.1;
    let (status, done) = person.post("risk/perform", yes(&loss["seen"])).await;
    assert_eq!(status, 200, "{done}");
    assert_eq!(std::fs::read_to_string(repo.join("file.txt")).unwrap(), "changed\n");

    // The screen sees what runs and what Git said, and waits for news.
    let seen = person.get("source-control/activity").await.1;
    let wait = format!("source-control/activity?since={}&wait_ms=15000", seen["next"]);
    let (news, copied) = tokio::join!(person.get(&wait), person.post("clone", clone));
    assert_eq!(copied.0, 200, "{}", copied.1);
    assert!(opened.join("copy").join("file.txt").exists());
    assert!(news.1["next"].as_u64() > seen["next"].as_u64(), "{}", news.1);
    let all = person.get("source-control/activity").await.1;
    let lines = all["lines"].as_array().unwrap();
    assert!(lines.iter().any(|line| line["run"] == "copying" && line["command"].as_str().unwrap().contains("clone")), "{all}");
    assert_eq!(all["running"], json!({}));

    // Sign-in details in an address reach no receipt, answer or log.
    let secret = json!({"root": repo, "change": {"change": "add_remote", "name": "secret", "url": "https://me:hunter2@example.invalid/a.git"}});
    let refused = person.post("change", secret).await;
    assert_ne!(refused.0, 200);
    let root = repo.to_string_lossy().replace('\\', "/");
    let receipts = store.database.list_kernel_events_for_aggregate("source_control_repo", &root).await.unwrap();
    let told = format!("{} {} {receipts:?}", refused.1, person.get("source-control/activity").await.1);
    assert!(!told.contains("hunter2"), "{told}");

    // Each change has a receipt before and after, in the name of the login.
    let by = |actor: &str, operation: &str, phase: &str, worked: Option<bool>| {
        let fits = receipts.iter().filter(|event| {
            let payload = &event.payload;
            event.actor.actor_id() == actor
                && payload["operation"] == operation
                && payload["phase"] == phase
                && payload["outcome"]["worked"].as_bool() == worked
        });
        fits.count()
    };
    assert_eq!((by("robot", "change", "before_git", None), by("robot", "change", "after_git", Some(true))), (3, 2), "{receipts:?}");
    assert_eq!(by("robot", "change", "after_git", Some(false)), 1);
    assert_eq!((by("owner", "risk", "after_git", Some(false)), by("owner", "risk", "after_git", Some(true))), (1, 1));
    assert!(receipts.iter().all(|event| event.actor.actor_id() != "forged"));
    store.surreal.shutdown().await.unwrap();
}
