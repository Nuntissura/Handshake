//! Source control of the folders that are opened in a workspace, with the crate [`handshake_git`].
//!
//! All under `/workspaces/:workspace_id/source-control`. `root` is the folder of the repository, `run` an optional id
//! that the caller makes up to find its progress again:
//!
//! - `GET  /repositories?depth=` → `{"repositories": [path]}` in the opened folders
//! - `GET  /activity?since=&wait_ms=` → the commands of Git since then, and what runs now; waits like a terminal does
//! - `POST /read` `{root, run?, read}` → [`handshake_git::Answer`]
//! - `POST /change` `{root, run?, change}` and `/network` `{root, run?, network}` → [`handshake_git::Done`]
//! - `POST /risk/prepare` `{root, run?, risk}` → [`handshake_git::Loss`]
//! - `POST /risk/perform` `{root, run?, risk, seen}` → [`handshake_git::Done`]
//! - `POST /init` `{root, run?}` and `/clone` `{parent, name, url, submodules?, run?}` → `{root}`
//!
//! A refusal of Git has the body of [`handshake_git::Error`]. Four rules hold for every route:
//!
//! - Rights come from the login: `fs.read` of the workspace to look, `fs.write` to change. What can lose work, and what
//!   decides where work is sent to, needs the login of a person.
//! - A repository is only reached when all its folders lie in folders that a person opened; see `opened_folders`.
//! - In a folder that the person does not trust, only reading works, and Git starts none of its programs.
//! - Every change has two receipts in the ledger: one before Git starts and one with the outcome.

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    extract::{Path as RoutePath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use handshake_git::{
    clone_repository, find_repositories, start_repository, without_sign_in, Change, Confirmed, Control, Done, Error,
    ErrorKind, Network, Read, Repository, Risk,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::authority::{self, AuthorizedResourceContext};
use super::opened_folders::{person, plain, reach, workspace_right, Reach};
use crate::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use crate::storage::surreal::resource_authority::ResourceAction;
use crate::AppState;
use activity::{Activities, Activity, Running};

mod activity;

#[derive(Clone)]
struct Api {
    state: AppState,
    activities: Activities,
}

pub fn routes(state: AppState) -> Router {
    let at = |name: &str| format!("/workspaces/:workspace_id/source-control/{name}");
    Router::new()
        .route(&at("repositories"), get(repositories))
        .route(&at("activity"), get(news))
        .route(&at("read"), post(read))
        .route(&at("change"), post(change))
        .route(&at("network"), post(network))
        .route(&at("risk/prepare"), post(prepare))
        .route(&at("risk/perform"), post(perform))
        .route(&at("init"), post(init))
        .route(&at("clone"), post(clone))
        .with_state(Api { state, activities: Activities::default() })
}

enum Refusal {
    /// Of the rights or the store.
    Rights(StatusCode, Json<Value>),
    Git(Error),
}

impl From<(StatusCode, Json<Value>)> for Refusal {
    fn from((status, body): (StatusCode, Json<Value>)) -> Self {
        Self::Rights(status, body)
    }
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        Self::Git(error)
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Self::Rights(status, body) => (status, body).into_response(),
            Self::Git(error) => {
                let status = match error.kind {
                    ErrorKind::Invalid | ErrorKind::NotARepository => StatusCode::BAD_REQUEST,
                    ErrorKind::Changed | ErrorKind::Refused | ErrorKind::NotTrusted | ErrorKind::Stopped => StatusCode::CONFLICT,
                    ErrorKind::Failed => StatusCode::UNPROCESSABLE_ENTITY,
                    ErrorKind::NoGit => StatusCode::SERVICE_UNAVAILABLE,
                };
                (status, Json(error)).into_response()
            }
        }
    }
}

type Answered<T> = Result<Json<T>, Refusal>;

// What comes in.

#[derive(Deserialize)]
struct ReadBody {
    root: PathBuf,
    run: Option<String>,
    read: Read,
}

#[derive(Deserialize)]
struct ChangeBody {
    root: PathBuf,
    run: Option<String>,
    change: Change,
}

#[derive(Deserialize)]
struct NetworkBody {
    root: PathBuf,
    run: Option<String>,
    network: Network,
}

#[derive(Deserialize)]
struct RiskBody {
    root: PathBuf,
    run: Option<String>,
    risk: Risk,
}

#[derive(Deserialize)]
struct PerformBody {
    root: PathBuf,
    run: Option<String>,
    risk: Risk,
    /// Of the loss that the person saw.
    seen: String,
}

#[derive(Deserialize)]
struct InitBody {
    root: PathBuf,
    run: Option<String>,
}

#[derive(Deserialize)]
struct CloneBody {
    parent: PathBuf,
    name: String,
    url: String,
    #[serde(default)]
    submodules: bool,
    run: Option<String>,
}

#[derive(Deserialize)]
struct Depth {
    #[serde(default = "usual_depth")]
    depth: usize,
}

fn usual_depth() -> usize {
    3
}

#[derive(Deserialize)]
struct Since {
    #[serde(default)]
    since: u64,
    #[serde(default)]
    wait_ms: u64,
}

// Who asks, and what that caller can reach.

struct Caller {
    right: AuthorizedResourceContext,
    reach: Reach,
    activity: Arc<Activity>,
}

impl Api {
    async fn caller(&self, headers: &HeaderMap, workspace_id: &str, action: ResourceAction) -> Result<Caller, Refusal> {
        let right = workspace_right(&self.state, headers, workspace_id, action).await?;
        let reach = reach(&self.state, headers, workspace_id, &right).await?;
        let activity = self.activities.of(&right.account_id, workspace_id);
        Ok(Caller { right, reach, activity })
    }
}

fn outside(what: &Path) -> Error {
    Error::new(ErrorKind::Refused, format!("{} is not in a folder that is opened in this workspace.", what.display()))
}

/// Open the repository of `root` after every folder of it was checked.
fn open(reach: &Reach, root: &Path, mut control: Control) -> Result<Repository, Error> {
    control.trusted = reach.holds(root).ok_or_else(|| outside(root))?;
    let repository = Repository::open(root, control.clone())?;
    let mut trusted = control.trusted;
    for place in repository.places()? {
        trusted &= reach.holds(&place).ok_or_else(|| {
            let place = place.display();
            let reason = format!("Git also uses {place} for this folder. Open that folder in this workspace too.");
            Error::new(ErrorKind::Refused, reason)
        })?;
    }
    if trusted == control.trusted {
        return Ok(repository);
    }
    control.trusted = trusted;
    Repository::open(root, control)
}

/// Sets the flag when the request is dropped, for example because the person stopped waiting.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Runs Git away from the threads of the server, and shows it as running when it has a `run`.
async fn on_disk<T: Send + 'static>(
    activity: Arc<Activity>,
    run: Option<String>,
    stop: Arc<AtomicBool>,
    work: impl FnOnce(Control) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    let run = run.filter(|run| !run.is_empty() && run.len() <= 64);
    let work = move || {
        let _running = run.clone().map(|run| Running::start(activity.clone(), run));
        let mut control = Control::default();
        control.stop = stop;
        if let Some(run) = run.clone() {
            let activity = activity.clone();
            control.progress = Some(Arc::new(move |text: &str| activity.said(&run, text)));
        }
        control.log = Some(Arc::new(move |line: &handshake_git::LogLine| activity.add(run.clone(), line)));
        work(control)
    };
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| {
        tracing::error!(target: "handshake_core::source_control", %error, "git work ended");
        Err(Error::new(ErrorKind::Failed, "The server could not finish this."))
    })
}

// Looking.

async fn repositories(
    State(api): State<Api>,
    RoutePath(workspace_id): RoutePath<String>,
    Query(Depth { depth }): Query<Depth>,
    headers: HeaderMap,
) -> Answered<Value> {
    let caller = api.caller(&headers, &workspace_id, ResourceAction::Read).await?;
    let found = on_disk(caller.activity, None, Arc::default(), move |_| {
        let folders = caller.reach.folders().filter(|folder| caller.reach.holds(folder).is_some());
        let mut found: Vec<PathBuf> = folders.flat_map(|folder| find_repositories(folder, depth.min(8))).collect();
        found.sort();
        found.dedup();
        Ok(found)
    })
    .await?;
    Ok(Json(json!({ "repositories": found })))
}

async fn news(
    State(api): State<Api>,
    RoutePath(workspace_id): RoutePath<String>,
    Query(Since { since, wait_ms }): Query<Since>,
    headers: HeaderMap,
) -> Answered<activity::News> {
    let right = workspace_right(&api.state, &headers, &workspace_id, ResourceAction::Read).await?;
    let activity = api.activities.of(&right.account_id, &workspace_id);
    Ok(Json(activity.news(since, Duration::from_millis(wait_ms)).await))
}

async fn read(
    State(api): State<Api>,
    RoutePath(workspace_id): RoutePath<String>,
    headers: HeaderMap,
    Json(ReadBody { root, run, read }): Json<ReadBody>,
) -> Answered<handshake_git::Answer> {
    let Caller { reach, activity, .. } = api.caller(&headers, &workspace_id, ResourceAction::Read).await?;
    let stop = StopOnDrop(Arc::default());
    let work = move |control| open(&reach, &root, control)?.read(&read);
    Ok(Json(on_disk(activity, run, stop.0.clone(), work).await?))
}

/// What an action would lose. For a remote it asks that remote, so it needs the right to change.
async fn prepare(
    State(api): State<Api>,
    RoutePath(workspace_id): RoutePath<String>,
    headers: HeaderMap,
    Json(RiskBody { root, run, risk }): Json<RiskBody>,
) -> Answered<handshake_git::Loss> {
    let Caller { reach, activity, .. } = api.caller(&headers, &workspace_id, ResourceAction::Update).await?;
    let stop = StopOnDrop(Arc::default());
    let work = move |control| {
        let repository = open(&reach, &root, control)?;
        stays_within(&reach, &risk)?;
        repository.prepare(&risk)
    };
    Ok(Json(on_disk(activity, run, stop.0.clone(), work).await?))
}

/// A worktree can be anywhere on the computer; one outside the opened folders is not removed from here.
fn stays_within(reach: &Reach, risk: &Risk) -> Result<(), Error> {
    match risk {
        Risk::RemoveWorktree { path } if path.exists() && reach.holds(path).is_none() => Err(outside(path)),
        _ => Ok(()),
    }
}

// Changing.

/// What a receipt says about an action.
struct Receipt {
    operation: &'static str,
    root: PathBuf,
    request: Value,
}

impl Receipt {
    fn new(operation: &'static str, root: &Path, request: &impl Serialize) -> Self {
        let mut request = serde_json::to_value(request).unwrap_or_default();
        without_secrets(&mut request);
        Self { operation, root: root.to_path_buf(), request }
    }
}

/// Take sign-in details out of every address, and replace the text of a file by its hash.
fn without_secrets(value: &mut Value) {
    match value {
        Value::String(text) => *text = without_sign_in(text),
        Value::Array(items) => items.iter_mut().for_each(without_secrets),
        Value::Object(fields) => {
            for (name, field) in fields {
                match field.as_str().filter(|_| name == "text") {
                    Some(text) => *field = json!({ "sha256": format!("{:x}", Sha256::digest(text)), "bytes": text.len() }),
                    None => without_secrets(field),
                }
            }
        }
        _ => {}
    }
}

/// Writes one receipt of a change; `outcome` is absent while Git has not started. The backend writes it itself, with
/// who asked in it: the caller's own rights to the ledger cover only the records of the store.
async fn record(
    state: &AppState,
    right: &AuthorizedResourceContext,
    receipt: &Receipt,
    started_as: Option<&str>,
    outcome: Option<Value>,
) -> Result<String, (StatusCode, Json<Value>)> {
    let actor = match right.actor_kind.as_str() {
        "operator" => KernelActor::Operator(right.actor_id.clone()),
        "system" => KernelActor::System(right.actor_id.clone()),
        _ => KernelActor::ModelAdapter(right.actor_id.clone()),
    };
    let root = plain(&receipt.root).to_string_lossy().replace('\\', "/");
    let mut event = NewKernelEvent::builder(
        "KTR-SOURCE-CONTROL",
        format!("SR-SOURCE-CONTROL-{}", right.session_id),
        KernelEventType::SourceControlOperationRecorded,
        actor,
    )
    .aggregate("source_control_repo", root.clone())
    .source_component("source_control_api")
    .payload(json!({
        "kind": "source_control_operation",
        "workspace_id": right.record_user_scope.workspace_id,
        "principal_id": right.principal_id,
        "session_id": right.session_id,
        "operation": receipt.operation,
        "repo_root": root,
        "request": receipt.request,
        "phase": if outcome.is_some() { "after_git" } else { "before_git" },
        "outcome": outcome,
    }));
    if let Some(started_as) = started_as {
        event = event.causation_id(started_as);
    }
    let failed = |error: String| {
        tracing::error!(target: "handshake_core::source_control", error, "receipt failed");
        (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "source_control_receipt_failed"})))
    };
    let event = event.build().map_err(|error| failed(error.to_string()))?;
    let stored = state.storage.append_kernel_event(event).await;
    stored.map(|stored| stored.event_id).map_err(|error| failed(authority::storage_error_cause(&error).to_owned()))
}

/// Does a change between its two receipts. It goes on when the caller is gone; only `stop` ends it.
async fn recorded<T: Serialize + Send + 'static>(
    state: AppState,
    caller: Caller,
    receipt: Receipt,
    run: Option<String>,
    stop: Arc<AtomicBool>,
    work: impl FnOnce(&Reach, Control) -> Result<T, Error> + Send + 'static,
) -> Result<T, Refusal> {
    let Caller { right, reach, activity } = caller;
    let whole = async move {
        let started_as = record(&state, &right, &receipt, None, None).await?;
        let result = on_disk(activity, run, stop, move |control| work(&reach, control)).await;
        let mut outcome = match &result {
            Ok(done) => json!({ "worked": true, "answer": done }),
            Err(error) => json!({ "worked": false, "error": error }),
        };
        without_secrets(&mut outcome);
        // Git is ready, so a failure here cannot undo the change. The first receipt is there, and the log names it.
        if record(&state, &right, &receipt, Some(&started_as), Some(outcome)).await.is_err() {
            tracing::error!(target: "handshake_core::source_control", started_as, "the outcome has no receipt");
        }
        result.map_err(Refusal::from)
    };
    tokio::spawn(whole).await.unwrap_or_else(|_| Err(authority::internal_error().into()))
}

async fn change(
    State(api): State<Api>,
    RoutePath(workspace_id): RoutePath<String>,
    headers: HeaderMap,
    Json(ChangeBody { root, run, change }): Json<ChangeBody>,
) -> Answered<Done> {
    // They decide where the work of the person is sent to, or which folder of this computer is read as a remote.
    if matches!(change, Change::AddRemote { .. } | Change::SetRemoteUrl { .. }) {
        person(&api.state, &headers).await?;
    }
    let caller = api.caller(&headers, &workspace_id, ResourceAction::Update).await?;
    let receipt = Receipt::new("change", &root, &change);
    let work = move |reach: &Reach, control: Control| {
        let repository = open(reach, &root, control)?;
        match &change {
            Change::AddWorktree { path, .. } if !reach.can_make(path) => Err(outside(path)),
            change => repository.change(change),
        }
    };
    recorded(api.state, caller, receipt, run, Arc::default(), work).await.map(Json)
}

async fn network(
    State(api): State<Api>,
    RoutePath(workspace_id): RoutePath<String>,
    headers: HeaderMap,
    Json(NetworkBody { root, run, network }): Json<NetworkBody>,
) -> Answered<Done> {
    let caller = api.caller(&headers, &workspace_id, ResourceAction::Update).await?;
    let receipt = Receipt::new("network", &root, &network);
    let stop = StopOnDrop(Arc::default());
    let work = move |reach: &Reach, control: Control| open(reach, &root, control)?.network(&network);
    recorded(api.state, caller, receipt, run, stop.0.clone(), work).await.map(Json)
}

/// The only way to what can lose work. The yes counts because of the login, never because of what the request says.
async fn perform(
    State(api): State<Api>,
    RoutePath(workspace_id): RoutePath<String>,
    headers: HeaderMap,
    Json(PerformBody { root, run, risk, seen }): Json<PerformBody>,
) -> Answered<Done> {
    let person = person(&api.state, &headers).await?;
    let caller = api.caller(&headers, &workspace_id, ResourceAction::Update).await?;
    let receipt = Receipt::new("risk", &root, &risk);
    let confirmed = Confirmed::by_person(person.identity.account_id, seen);
    let work = move |reach: &Reach, control: Control| {
        let repository = open(reach, &root, control)?;
        stays_within(reach, &risk)?;
        repository.perform(&risk, &confirmed)
    };
    recorded(api.state, caller, receipt, run, Arc::default(), work).await.map(Json)
}

async fn init(
    State(api): State<Api>,
    RoutePath(workspace_id): RoutePath<String>,
    headers: HeaderMap,
    Json(InitBody { root, run }): Json<InitBody>,
) -> Answered<Value> {
    let caller = api.caller(&headers, &workspace_id, ResourceAction::Update).await?;
    let receipt = Receipt::new("init", &root, &json!({}));
    let work = move |reach: &Reach, control: Control| {
        reach.holds(&root).ok_or_else(|| outside(&root))?;
        start_repository(&root, &control)?;
        Ok(json!({ "root": root }))
    };
    recorded(api.state, caller, receipt, run, Arc::default(), work).await.map(Json)
}

/// Only for a person: the address can be any place that the person can sign in to, or a folder of this computer.
async fn clone(
    State(api): State<Api>,
    RoutePath(workspace_id): RoutePath<String>,
    headers: HeaderMap,
    Json(CloneBody { parent, name, url, submodules, run }): Json<CloneBody>,
) -> Answered<Value> {
    person(&api.state, &headers).await?;
    let caller = api.caller(&headers, &workspace_id, ResourceAction::Update).await?;
    let request = json!({ "url": url, "submodules": submodules });
    let receipt = Receipt::new("clone", &parent.join(&name), &request);
    let stop = StopOnDrop(Arc::default());
    let work = move |reach: &Reach, control: Control| {
        reach.holds(&parent).ok_or_else(|| outside(&parent))?;
        let root = clone_repository(&url, &parent, &name, submodules, &control)?;
        Ok(json!({ "root": root }))
    };
    recorded(api.state, caller, receipt, run, stop.0.clone(), work).await.map(Json)
}
