//! The calls of the backend.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use handshake_backend_loom::LoomBackend;
use handshake_git::{Answer, Error, ErrorKind, Read};
use handshake_source_control::{same_file_key, Ask, Reply, Request};
use handshake_source_control_screen::{Folder, New};
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

const TO_READ: Duration = Duration::from_secs(60);
const TO_CHANGE: Duration = Duration::from_secs(10 * 60);
/// The person can stop it, so this only ends what nobody looks at any more.
const TO_REMOTE: Duration = Duration::from_secs(30 * 60);

/// The name of the requests that only look whether something changed.
pub(crate) const LOOK: &str = "look";

#[derive(Clone)]
pub(crate) struct Place {
    pub backend: Arc<LoomBackend>,
    pub workspace: String,
}

impl PartialEq for Place {
    fn eq(&self, other: &Self) -> bool {
        self.workspace == other.workspace
            && self.backend.account_id() == other.backend.account_id()
            && self.backend.is_signed_in() == other.backend.is_signed_in()
    }
}

#[derive(Deserialize)]
struct Opened {
    folders: Vec<OpenedFolder>,
    revision: i64,
}

#[derive(Deserialize)]
struct OpenedFolder {
    path: PathBuf,
    trusted: bool,
}

/// What Git did since the last look.
#[derive(Deserialize)]
pub(crate) struct Activity {
    pub lines: Vec<ActivityLine>,
    pub running: std::collections::BTreeMap<String, String>,
    pub next: u64,
}

#[derive(Deserialize)]
pub(crate) struct ActivityLine {
    pub run: Option<String>,
    pub folder: PathBuf,
    pub command: String,
    pub millis: u64,
    pub worked: bool,
    pub said: String,
}

fn failed(reason: impl Into<String>) -> Error {
    Error { kind: ErrorKind::Failed, reason: reason.into() }
}

/// What the backend says when it is not Git that refuses.
fn refusal(status: reqwest::StatusCode, body: &[u8]) -> Error {
    if let Ok(error) = serde_json::from_slice(body) {
        return error;
    }
    let body: Value = serde_json::from_slice(body).unwrap_or_default();
    let why = body["reason"].as_str().or(body["error"].as_str()).unwrap_or_default();
    failed(match (status.as_u16(), why) {
        (401, _) => "Sign in again.".to_owned(),
        (403, _) => "This account may not do that here.".to_owned(),
        (_, "folders_changed") => "The opened folders changed meanwhile. Try it again.".to_owned(),
        (_, "") => format!("The backend answered {status}."),
        (_, why) => format!("The backend refused this: {why}"),
    })
}

impl Place {
    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        route: &str,
        limit: Duration,
        body: Option<Value>,
    ) -> Result<T, Error> {
        let path = format!("workspaces/{}/{route}", self.workspace);
        let fill = |request: reqwest::RequestBuilder| match &body {
            Some(body) => request.json(body),
            None => request,
        };
        let (status, answer) = self.backend.reach(method, &path, limit, fill).await.map_err(failed)?;
        if !status.is_success() {
            return Err(refusal(status, &answer));
        }
        serde_json::from_slice(&answer).map_err(|error| failed(format!("The answer of the backend is not understood: {error}")))
    }

    async fn post<T: DeserializeOwned>(&self, route: &str, limit: Duration, body: Value) -> Result<T, Error> {
        self.call(Method::POST, &format!("source-control/{route}"), limit, Some(body)).await
    }

    pub async fn ask(&self, request: Request, run: &str) -> Result<Reply, Error> {
        let root = request.root;
        match request.ask {
            Ask::Read(read) => {
                let body = json!({ "root": root, "run": run, "read": read });
                self.post("read", TO_READ, body).await.map(Reply::Answer)
            }
            Ask::Change(change) => {
                let body = json!({ "root": root, "run": run, "change": change });
                self.post("change", TO_CHANGE, body).await.map(Reply::Done)
            }
            Ask::Network(network) => {
                let body = json!({ "root": root, "run": run, "network": network });
                self.post("network", TO_REMOTE, body).await.map(Reply::Done)
            }
            Ask::Prepare(risk) => {
                let body = json!({ "root": root, "run": run, "risk": risk });
                self.post("risk/prepare", TO_CHANGE, body).await.map(Reply::Loss)
            }
            Ask::Perform { risk, seen } => {
                let body = json!({ "root": root, "run": run, "risk": risk, "seen": seen });
                self.post("risk/perform", TO_CHANGE, body).await.map(Reply::Done)
            }
        }
    }

    pub async fn look(&self, root: &Path, read: Read) -> Result<Answer, Error> {
        self.post("read", TO_READ, json!({ "root": root, "run": LOOK, "read": read })).await
    }

    pub async fn make(&self, new: New) -> Result<PathBuf, String> {
        #[derive(Deserialize)]
        struct Made {
            root: PathBuf,
        }
        let made: Result<Made, Error> = match new {
            New::Start { root } => self.post("init", TO_CHANGE, json!({ "root": root })).await,
            New::Clone { parent, name, url } => {
                let body = json!({ "parent": parent, "name": name, "url": url, "submodules": true });
                self.post("clone", TO_REMOTE, body).await
            }
        };
        made.map(|made| made.root).map_err(|error| error.reason)
    }

    pub async fn repositories(&self) -> Result<Vec<PathBuf>, Error> {
        #[derive(Deserialize)]
        struct Found {
            repositories: Vec<PathBuf>,
        }
        let found: Found = self.call(Method::GET, "source-control/repositories", TO_READ, None).await?;
        Ok(found.repositories)
    }

    async fn opened(&self) -> Result<Opened, Error> {
        self.call(Method::GET, "opened-folders", TO_READ, None).await
    }

    pub async fn folders(&self) -> Result<Vec<Folder>, Error> {
        let opened = self.opened().await?;
        Ok(opened.folders.into_iter().map(|OpenedFolder { path, trusted }| Folder { path, trusted }).collect())
    }

    /// The backend refuses it when somebody else changed the list since it was read.
    async fn store(&self, opened: Opened) -> Result<(), String> {
        // It also refuses a list with a folder that is gone.
        let folders = opened.folders.into_iter().filter(|one| one.path.is_dir());
        let folders: Vec<Value> = folders.map(|one| json!({ "path": one.path, "trusted": one.trusted })).collect();
        let body = json!({ "folders": folders, "revision": opened.revision });
        let stored: Result<Value, Error> = self.call(Method::PUT, "opened-folders", TO_READ, Some(body)).await;
        stored.map(drop).map_err(|error| error.reason)
    }

    /// Only this one folder becomes trusted.
    pub async fn trust(&self, folder: &Path) -> Result<(), String> {
        let mut opened = self.opened().await.map_err(|error| error.reason)?;
        let key = same_file_key(folder);
        opened.folders.iter_mut().filter(|one| same_file_key(&one.path) == key).for_each(|one| one.trusted = true);
        self.store(opened).await
    }

    /// The person opened and closed these folders in the window. A new one is not trusted.
    pub async fn open_and_close(&self, opened_now: &[PathBuf], closed: &[PathBuf]) -> Result<(), String> {
        let mut opened = self.opened().await.map_err(|error| error.reason)?;
        let has = |folders: &[OpenedFolder], path: &Path| {
            folders.iter().any(|one| same_file_key(&one.path) == same_file_key(path))
        };
        let before = opened.folders.len();
        opened.folders.retain(|one| !closed.iter().any(|path| same_file_key(path) == same_file_key(&one.path)));
        let mut changed = opened.folders.len() != before;
        for path in opened_now {
            if path.is_dir() && !has(&opened.folders, path) {
                opened.folders.push(OpenedFolder { path: path.clone(), trusted: false });
                changed = true;
            }
        }
        if changed { self.store(opened).await } else { Ok(()) }
    }

    pub async fn activity(&self, since: u64, wait: Duration) -> Result<Activity, Error> {
        let route = format!("source-control/activity?since={since}&wait_ms={}", wait.as_millis());
        self.call(Method::GET, &route, TO_READ, None).await
    }
}
