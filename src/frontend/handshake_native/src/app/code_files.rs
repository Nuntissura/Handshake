//! The code index of the folder, without the screen toolkit. New, rename and delete are in the files crate.
use handshake_backend_connection::Authorize as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use handshake_code_editor_files::plain;
use crate::local_account::AuthenticatedContext;

pub(super) use handshake_code_editor_files::{
    delete_to_recycle_bin, is_inside, keep_inside, new_file, new_folder, rename,
};

/// Files the index will look at, for the progress line. The server does not report its own progress.
pub(super) fn count_files(root: &Path, stop: &std::sync::atomic::AtomicBool) -> usize {
    let mut dirs = vec![root.to_path_buf()];
    let mut files = 0;
    while let Some(dir) = dirs.pop() {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_file() {
                files += 1;
            } else if kind.is_dir() && !["", ".git", "node_modules", "target"].contains(&entry.file_name().to_str().unwrap_or_default()) {
                dirs.push(entry.path());
            }
        }
    }
    files
}

/// Where and as whom the index is asked.
#[derive(Clone)]
pub(super) struct IndexServer {
    pub(super) base_url: String,
    pub(super) workspace_id: String,
    pub(super) session_run_id: String,
    pub(super) account: Option<Arc<AuthenticatedContext>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Indexed {
    pub(super) symbols: u64,
    pub(super) files: u64,
    pub(super) unchanged: u64,
    pub(super) failed: u64,
}

/// What the screen tells a running index task, and what the task says back.
#[derive(Default)]
pub(super) struct IndexRun {
    /// The person pressed Stop.
    pub(super) stop: AtomicBool,
    /// The server answers only when it is done and cannot be told to stop.
    pub(super) waits_for_end: AtomicBool,
    /// Files done and files in all, while the server says.
    pub(super) progress: Mutex<Option<(u64, Option<u64>)>>,
}

#[derive(Debug)]
pub(super) enum IndexEnd {
    /// The workspace's index is of this other folder; the person decides before it is replaced.
    OtherFolder(String),
    Finished(Indexed),
    /// Stopped by the server; what was indexed up to then is kept.
    Stopped,
    /// Stop was pressed before the server was asked to index.
    NotStarted,
}

/// A status question or a Stop is answered soon; only the indexing itself may take long.
const SHORT: Duration = Duration::from_secs(10);
const ASK_PROGRESS_EVERY: Duration = Duration::from_secs(1);
/// Status questions without an answer before the app stops waiting.
const GIVE_UP_AFTER: u32 = 30;

fn same_folder(a: &str, b: &str) -> bool {
    let normal = |path: &str| {
        let path = path.replace('\\', "/");
        let path = path.strip_prefix("//?/").unwrap_or(&path).trim_end_matches('/');
        if cfg!(windows) {
            path.to_lowercase()
        } else {
            path.to_owned()
        }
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

impl IndexServer {
    /// The answer and its status; the body of a refusal may be empty.
    async fn send(
        &self,
        request: impl FnOnce(&reqwest::Client, String) -> reqwest::RequestBuilder,
    ) -> Result<(reqwest::StatusCode, Value), String> {
        use crate::backend_client as headers;
        let client = handshake_backend_connection::shared_client();
        let builder = request(&client, self.base_url.trim_end_matches('/').to_owned())
            .header(headers::HSK_HEADER_ACTOR_ID, headers::DOC_ACTOR_ID)
            .header(headers::HSK_HEADER_ACTOR_KIND, headers::DOC_ACTOR_KIND)
            .header(headers::HSK_HEADER_KERNEL_TASK_RUN_ID, format!("native-code-index-{}", self.workspace_id))
            .header(headers::HSK_HEADER_SESSION_RUN_ID, &self.session_run_id);
        let request = match &self.account {
            Some(account) => account.authorize(builder)?,
            None => builder.build().map_err(|error| error.to_string())?,
        };
        let response = client.execute(request).await.map_err(|error| error.to_string())?;
        if let Some(account) = &self.account {
            account.observe_status(response.status());
        }
        let status = response.status();
        let body = response.json::<Value>().await;
        match body {
            Ok(body) => Ok((status, body)),
            Err(error) if status.is_success() => Err(error.to_string()),
            Err(_) => Ok((status, Value::Null)),
        }
    }

    fn index_url(&self, base: &str, tail: &str) -> String {
        format!("{base}/workspaces/{}/code-nav/index{tail}", self.workspace_id)
    }

    async fn status(&self) -> Result<(reqwest::StatusCode, Value), String> {
        self.send(|client, base| client.get(self.index_url(&base, "/status")).timeout(SHORT)).await
    }

    /// Index the folder. `replace` once the person agreed to replace the index of another folder.
    pub(super) async fn index(&self, root: &Path, replace: bool, run: &IndexRun) -> Result<IndexEnd, String> {
        let root = plain(root);
        if !replace {
            if let Some(other) = self.indexed_folder().await?.filter(|other| !same_folder(other, &root)) {
                return Ok(IndexEnd::OtherFolder(other));
            }
        }
        // A server with a status route starts at once and takes a Stop; the older one answers at the end.
        if !matches!(self.status().await, Ok((status, _)) if status.is_success()) {
            run.waits_for_end.store(true, Ordering::SeqCst);
        }
        if run.stop.load(Ordering::SeqCst) {
            return Ok(IndexEnd::NotStarted);
        }
        let body = serde_json::json!({ "root_path": root, "background": true });
        let (status, answer) = self
            .send(|client, base| {
                client.post(self.index_url(&base, "")).timeout(Duration::from_secs(45)).json(&body)
            })
            .await?;
        let started = status == reqwest::StatusCode::ACCEPTED
            || (status == reqwest::StatusCode::CONFLICT && answer["error"] == "index_running");
        if started {
            if let Some(run_id) = answer["run_id"].as_str() {
                run.waits_for_end.store(false, Ordering::SeqCst);
                return self.follow(run_id, run).await;
            }
        }
        if status == reqwest::StatusCode::OK {
            return Ok(IndexEnd::Finished(indexed(&answer, "files_indexed")));
        }
        Err(format!("the server answered {status}"))
    }

    /// Ask how far a started run is until it ends; pass a Stop on to it.
    async fn follow(&self, run_id: &str, run: &IndexRun) -> Result<IndexEnd, String> {
        let mut stop_sent = false;
        let mut unanswered = 0;
        loop {
            if !stop_sent && run.stop.load(Ordering::SeqCst) {
                let body = serde_json::json!({ "run_id": run_id });
                let sent = self
                    .send(|client, base| client.post(self.index_url(&base, "/stop")).timeout(SHORT).json(&body))
                    .await;
                // `not_running` (409): it ended by itself, and the status says how.
                stop_sent = sent.is_ok_and(|(status, _)| {
                    status.is_success() || status == reqwest::StatusCode::CONFLICT
                });
            }
            tokio::time::sleep(ASK_PROGRESS_EVERY).await;
            let answer = match self.status().await {
                Ok((status, answer)) if status.is_success() => answer,
                _ => {
                    unanswered += 1;
                    if unanswered >= GIVE_UP_AFTER {
                        return Err("the server no longer answers; it may still be indexing".to_owned());
                    }
                    continue;
                }
            };
            unanswered = 0;
            if answer["run_id"].as_str() != Some(run_id) {
                return Err("the server no longer knows this run and did not say how it ended".to_owned());
            }
            *run.progress.lock().unwrap_or_else(|error| error.into_inner()) =
                Some((answer["files_done"].as_u64().unwrap_or_default(), answer["files_total"].as_u64()));
            match answer["state"].as_str() {
                Some("running" | "stopping") => {}
                Some("stopped") => return Ok(IndexEnd::Stopped),
                Some("completed") => return Ok(IndexEnd::Finished(indexed(&answer, "files_done"))),
                _ => {
                    let why = answer["error"].as_str().unwrap_or("the server gave no reason");
                    return Err(why.to_owned());
                }
            }
        }
    }

    /// The folder this workspace's code index was made from, if it has one.
    pub(super) async fn indexed_folder(&self) -> Result<Option<String>, String> {
        let (status, answer) = self
            .send(|client, base| {
                client
                    .get(format!("{base}/knowledge/ingestion/roots"))
                    .query(&[("workspace_id", self.workspace_id.as_str())])
                    .timeout(SHORT)
            })
            .await?;
        if !status.is_success() {
            return Err(format!("the server answered {status}"));
        }
        let roots = answer["roots"].as_array().ok_or("the server did not list its sources")?;
        Ok(roots.iter().find_map(|root| {
            let folder = root["display_name"].as_str()?.strip_prefix("code-nav-index")?;
            Some(folder.trim().to_owned())
        }))
    }
}
