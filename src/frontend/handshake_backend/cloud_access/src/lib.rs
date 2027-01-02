//! The calls for the API keys of cloud models and for logging in with the program of a provider. No error here repeats
//! what was sent.

use std::time::Duration;

use handshake_app_state_cloud_access::login::{self, Kind, Session, Stage};
use handshake_app_state_cloud_access::providers::{self, KeyRow, List, LoginRow, LoginStatus};
use handshake_app_state_cloud_access::{takes_key, LOGIN_PROVIDERS};
use handshake_backend_loom::{part, LoomBackend};
use reqwest::{Method, RequestBuilder};
use serde_json::{json, Value};
use zeroize::Zeroizing;

/// The backend runs the program of each provider for at most five seconds and also reads the keychain; on a busy
/// computer more than ten seconds were measured.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
const KEY_TIMEOUT: Duration = Duration::from_secs(5);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn ask_providers(backend: &LoomBackend, ask: providers::Ask) -> providers::Answer {
    match ask {
        providers::Ask::List { change } => {
            let answer = value(backend, Method::GET, "model-access/providers", LIST_TIMEOUT, |request| request).await;
            providers::Answer::List { change, list: answer.ok().as_ref().map(list) }
        }
        providers::Ask::Store { provider, change, key } => {
            let done = store(backend, &provider, key).await.is_ok();
            providers::Answer::Stored { provider, change, done }
        }
        providers::Ask::Remove { provider, change } => {
            let path = format!("model-access/byok/{}/key", part(&provider));
            let done = accepted(backend, Method::DELETE, &path, KEY_TIMEOUT, |request| request).await.is_ok();
            providers::Answer::Removed { provider, change, done }
        }
    }
}

pub async fn ask_login(backend: &LoomBackend, ask: login::Ask) -> login::Answer {
    let of = |session: &str| format!("model-access/cli-bridge-login/{}", part(session));
    let (turn, kind, result) = match ask {
        login::Ask::Start { turn, provider } => (turn, Kind::Start, start(backend, &provider).await),
        login::Ask::Poll { turn, session: id } => {
            (turn, Kind::Poll, session(backend, Method::GET, &of(&id), |request| request).await)
        }
        login::Ask::Send { turn, session: id, text } => {
            #[derive(serde::Serialize)]
            struct Body<'a> {
                input: &'a str,
            }
            let path = format!("{}/input", of(&id));
            let sent = session(backend, Method::POST, &path, |request| request.json(&Body { input: text.as_str() }));
            (turn, Kind::Send, sent.await)
        }
        login::Ask::Cancel { turn, session: id } => {
            let path = format!("{}/cancel", of(&id));
            (turn, Kind::Cancel, session(backend, Method::POST, &path, |request| request.json(&json!({}))).await)
        }
    };
    login::Answer { turn, kind, result }
}

async fn accepted(
    backend: &LoomBackend,
    method: Method,
    path: &str,
    limit: Duration,
    fill: impl FnOnce(RequestBuilder) -> RequestBuilder,
) -> Result<Vec<u8>, ()> {
    let (status, body) = backend.reach(method, path, limit, fill).await.map_err(drop)?;
    status.is_success().then_some(body).ok_or(())
}

async fn value(
    backend: &LoomBackend,
    method: Method,
    path: &str,
    limit: Duration,
    fill: impl FnOnce(RequestBuilder) -> RequestBuilder,
) -> Result<Value, ()> {
    serde_json::from_slice(&accepted(backend, method, path, limit, fill).await?).map_err(drop)
}

async fn store(backend: &LoomBackend, provider: &str, key: Zeroizing<String>) -> Result<(), ()> {
    #[derive(serde::Serialize)]
    struct Body<'a> {
        api_key: &'a str,
    }
    let path = format!("model-access/byok/{}/key", part(provider));
    let fill = |request: RequestBuilder| request.json(&Body { api_key: key.as_str() });
    accepted(backend, Method::PUT, &path, KEY_TIMEOUT, fill).await.map(drop)
}

async fn start(backend: &LoomBackend, provider: &str) -> Result<Session, ()> {
    let path = format!("model-access/cli-bridge/{}/login", part(provider));
    let answer = value(backend, Method::POST, &path, LOGIN_TIMEOUT, |request| request.json(&json!({}))).await?;
    if answer["provider"].as_str() != Some(provider) {
        return Err(());
    }
    read_session(&answer)
}

async fn session(
    backend: &LoomBackend,
    method: Method,
    path: &str,
    fill: impl FnOnce(RequestBuilder) -> RequestBuilder,
) -> Result<Session, ()> {
    read_session(&value(backend, method, path, LOGIN_TIMEOUT, fill).await?)
}

fn read_session(answer: &Value) -> Result<Session, ()> {
    let id = answer["session_id"].as_str().filter(|id| !id.is_empty()).ok_or(())?.to_owned();
    let stage = answer["status"].as_str().and_then(Stage::from_wire).ok_or(())?;
    Ok(Session { id, stage, transcript: answer["transcript"].as_str().unwrap_or_default().to_owned() })
}

/// Only the providers that Handshake knows, and a login only with the one command it knows for it.
fn list(answer: &Value) -> List {
    let rows = |field: &str| answer[field].as_array().map(Vec::as_slice).unwrap_or_default();
    List { keys: rows("byok").iter().filter_map(key_row).collect(), logins: rows("cli_bridge").iter().filter_map(login_row).collect() }
}

fn label(row: &Value, provider: &str) -> String {
    row["label"].as_str().unwrap_or(provider).to_owned()
}

fn key_row(row: &Value) -> Option<KeyRow> {
    let provider = row["provider"].as_str().filter(|provider| takes_key(provider))?;
    let configured = row["status"].as_str() == Some("configured");
    Some(KeyRow { provider: provider.to_owned(), label: label(row, provider), configured })
}

fn login_row(row: &Value) -> Option<LoginRow> {
    let provider = row["provider"].as_str()?;
    let (_, program, args) = LOGIN_PROVIDERS.iter().find(|(id, _, _)| *id == provider)?;
    let login = &row["login"];
    let given = login["args"].as_array()?;
    let same = given.len() == args.len() && given.iter().zip(*args).all(|(given, arg)| given.as_str() == Some(*arg));
    if login["program"].as_str() != Some(*program) || !same {
        return None;
    }
    Some(LoginRow {
        provider: provider.to_owned(),
        label: label(row, provider),
        status: LoginStatus::from_wire(row["auth_status"].as_str().unwrap_or_default()),
        hint: login["hint"].as_str().unwrap_or_default().to_owned(),
    })
}
