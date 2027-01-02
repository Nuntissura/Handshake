//! Reads and changes engine profiles, and asks the backend about the model folder of the computer.

use std::time::Duration;

use handshake_app_state_engine_profiles::model_folder;
use handshake_app_state_engine_profiles::wire::{ChangeRequest, ProfileRegistry, ProfileSnapshot};
use handshake_app_state_engine_profiles::{Answer, Ask, Found, Question};
use handshake_backend_loom::{part, LoomBackend};
use reqwest::{Method, RequestBuilder};
use serde::de::DeserializeOwned;
use serde_json::json;

const PROFILES: Duration = Duration::from_secs(5);
/// A folder on a slow disk with many models.
const FOLDER: Duration = Duration::from_secs(60);

pub async fn ask(backend: &LoomBackend, ask: Ask) -> Answer {
    let found = match ask.question {
        Question::List => Found::Profiles(list(backend, &ask.workspace).await),
        Question::Change(request) => Found::Profiles(change(backend, &ask.workspace, &request).await),
        Question::Folder(question) => Found::Folder(
            folder(backend, question).await
                .map_err(|error| format!("The model folder could not be reached: {error}")),
        ),
    };
    Answer { turn: ask.turn, found }
}

/// Stores a profile that the backend itself offered, unless another window did so in the meantime.
pub async fn store_offer(backend: &LoomBackend, workspace: &str, offer: ProfileSnapshot) -> Result<(), String> {
    let known = list(backend, workspace).await?;
    if known.holds(&offer) {
        return Ok(());
    }
    change(backend, workspace, &known.create(offer, "operator_standard_engine_profile")).await.map(drop)
}

async fn list(backend: &LoomBackend, workspace: &str) -> Result<ProfileRegistry, String> {
    read(backend, Method::GET, &path(workspace), PROFILES, |request| request).await
}

async fn change(backend: &LoomBackend, workspace: &str, wanted: &ChangeRequest) -> Result<ProfileRegistry, String> {
    read(backend, Method::POST, &path(workspace), PROFILES, |request| request.json(wanted)).await
}

fn path(workspace: &str) -> String {
    format!("workspaces/{}/engine-profiles", part(workspace))
}

async fn folder(backend: &LoomBackend, question: model_folder::Question) -> Result<model_folder::Found, String> {
    use model_folder::{Found, Question};
    const PATH: &str = "operator-chat/model-folder";
    match question {
        Question::Read => read(backend, Method::GET, PATH, FOLDER, |request| request).await.map(Found::Folder),
        Question::Choose(folder) => {
            let body = json!({ "folder": folder });
            read(backend, Method::PUT, PATH, FOLDER, |request| request.json(&body)).await.map(Found::Folder)
        }
        Question::Prepare { model, engine } => {
            let body = json!({ "model": model, "engine": engine.id() });
            let path = format!("{PATH}/profile");
            read(backend, Method::POST, &path, FOLDER, |request| request.json(&body)).await.map(Found::Prepared)
        }
    }
}

async fn read<T: DeserializeOwned>(
    backend: &LoomBackend,
    method: Method,
    path: &str,
    limit: Duration,
    fill: impl FnOnce(RequestBuilder) -> RequestBuilder,
) -> Result<T, String> {
    let (status, body) = backend.reach(method, path, limit, fill).await?;
    if !status.is_success() {
        let text = String::from_utf8_lossy(&body);
        return Err(format!("the backend answered {status}: {}", text.trim()));
    }
    serde_json::from_slice(&body).map_err(|error| error.to_string())
}
