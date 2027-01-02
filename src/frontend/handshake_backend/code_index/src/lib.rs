//! Indexes the code of a folder for a workspace. The backend does it in the background; this follows the run.

use std::path::Path;
use std::time::Duration;

use handshake_app_state_code_index::{Answer, Ask, End, Indexed, Signals};
use handshake_backend_loom::{part, LoomBackend};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

/// A question or a Stop is answered soon; to start a run the backend may have to wait for another one.
const SHORT: Duration = Duration::from_secs(10);
const START: Duration = Duration::from_secs(45);
const ASK_PROGRESS_EVERY: Duration = Duration::from_secs(1);
/// Questions without an answer before the app stops waiting.
const GIVE_UP_AFTER: u32 = 30;

/// `session` names the run of this window in the records of the backend.
pub async fn ask(backend: &LoomBackend, session: &str, ask: Ask) -> Answer {
    match ask {
        Ask::Present { workspace } => {
            let answer = indexed_folder(backend, &workspace).await.map(|folder| folder.is_some());
            Answer::Present { workspace, answer }
        }
        Ask::Run { workspace, folder, replace, signals } => {
            let result = Run { backend, session, workspace: &workspace, signals: &signals }.index(&folder, replace).await;
            Answer::Ended { signals, result }
        }
    }
}

/// The folder that the index of this workspace was made from, if it has one.
async fn indexed_folder(backend: &LoomBackend, workspace: &str) -> Result<Option<String>, String> {
    let fill = |request: reqwest::RequestBuilder| request.query(&[("workspace_id", workspace)]);
    let (status, body) = backend.reach(Method::GET, "knowledge/ingestion/roots", SHORT, fill).await?;
    if !status.is_success() {
        return Err(format!("the backend answered {status}"));
    }
    let answer: Value = serde_json::from_slice(&body).map_err(|error| error.to_string())?;
    let roots = answer["roots"].as_array().ok_or("the backend did not list its sources")?;
    Ok(roots.iter().find_map(|root| {
        let folder = root["display_name"].as_str()?.strip_prefix("code-nav-index")?;
        Some(folder.trim().to_owned())
    }))
}

fn same_folder(a: &str, b: &str) -> bool {
    let normal = |path: &str| {
        let path = path.replace('\\', "/");
        let path = path.strip_prefix("//?/").unwrap_or(&path).trim_end_matches('/');
        if cfg!(windows) { path.to_lowercase() } else { path.to_owned() }
    };
    normal(a) == normal(b)
}

fn indexed(answer: &Value, files: &str) -> Indexed {
    let number = |name: &str| answer[name].as_u64().unwrap_or_default();
    Indexed {
        symbols: number("symbol_count"),
        files: number(files),
        unchanged: number("files_unchanged"),
        failed: number("files_failed"),
    }
}

struct Run<'a> {
    backend: &'a LoomBackend,
    session: &'a str,
    workspace: &'a str,
    signals: &'a Signals,
}

impl Run<'_> {
    async fn send(&self, method: Method, tail: &str, limit: Duration, body: Option<Value>) -> Result<(StatusCode, Value), String> {
        let path = format!("workspaces/{}/code-nav/index{tail}", part(self.workspace));
        let fill = |request: reqwest::RequestBuilder| {
            let request = request
                .header("x-hsk-actor-id", "handshake-native-editor")
                .header("x-hsk-actor-kind", "operator")
                .header("x-hsk-kernel-task-run-id", format!("native-code-index-{}", self.workspace))
                .header("x-hsk-session-run-id", self.session);
            match &body {
                Some(body) => request.json(body),
                None => request,
            }
        };
        let (status, answer) = self.backend.reach(method, &path, limit, fill).await?;
        match serde_json::from_slice(&answer) {
            Ok(answer) => Ok((status, answer)),
            Err(error) if status.is_success() => Err(error.to_string()),
            // The body of a refusal may be empty.
            Err(_) => Ok((status, Value::Null)),
        }
    }

    async fn index(&self, folder: &Path, replace: bool) -> Result<End, String> {
        let folder = folder.to_string_lossy();
        if !replace {
            let indexed = indexed_folder(self.backend, self.workspace).await?;
            if let Some(other) = indexed.filter(|other| !same_folder(other, &folder)) {
                return Ok(End::OtherFolder(other));
            }
        }
        if self.signals.is_stopped() {
            return Ok(End::NotStarted);
        }
        let body = json!({ "root_path": folder, "background": true });
        let (status, answer) = self.send(Method::POST, "", START, Some(body)).await?;
        let runs = status == StatusCode::ACCEPTED || (status == StatusCode::CONFLICT && answer["error"] == "index_running");
        match answer["run_id"].as_str().filter(|_| runs) {
            Some(run) => self.follow(run).await,
            None => Err(format!("the backend answered {status}")),
        }
    }

    /// Asks how far the run is until it ends, and passes a Stop on to it.
    async fn follow(&self, run: &str) -> Result<End, String> {
        let mut stop_sent = false;
        let mut unanswered = 0;
        loop {
            if !stop_sent && self.signals.is_stopped() {
                let sent = self.send(Method::POST, "/stop", SHORT, Some(json!({ "run_id": run }))).await;
                // 409: it ended by itself, and the status says how.
                stop_sent = sent.is_ok_and(|(status, _)| status.is_success() || status == StatusCode::CONFLICT);
            }
            tokio::time::sleep(ASK_PROGRESS_EVERY).await;
            let answer = match self.send(Method::GET, "/status", SHORT, None).await {
                Ok((status, answer)) if status.is_success() => answer,
                _ => {
                    unanswered += 1;
                    if unanswered >= GIVE_UP_AFTER {
                        return Err("the backend no longer answers; it may still be indexing".to_owned());
                    }
                    continue;
                }
            };
            unanswered = 0;
            if answer["run_id"].as_str() != Some(run) {
                return Err("the backend no longer knows this run and did not say how it ended".to_owned());
            }
            self.signals.report(answer["files_done"].as_u64().unwrap_or_default(), answer["files_total"].as_u64());
            match answer["state"].as_str() {
                Some("running" | "stopping") => {}
                Some("stopped") => return Ok(End::Stopped),
                Some("completed") => return Ok(End::Finished(indexed(&answer, "files_done"))),
                _ => return Err(answer["error"].as_str().unwrap_or("the backend gave no reason").to_owned()),
            }
        }
    }
}
