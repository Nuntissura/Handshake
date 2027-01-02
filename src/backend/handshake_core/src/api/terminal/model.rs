//! The terminals in which models work, for the people of a workspace.
//!
//! Whoever may open a terminal in the workspace may also watch every one of a model there, take it over and give it
//! back: typing in it is the same power. Whoever may only read the workspace watches the models of their own account.
//! While a person has the terminal, the model cannot type. It gets it back when the person says so, signs out, loses
//! the right, or when their app stops reading. After a restart of the backend no terminal is left that anyone could
//! hold. The Flight Recorder keeps every change of hands, see [`crate::terminal::runtime`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{command_log, login_over, person, unknown, OutputQuery, Refusal, CHECK_EVERY, IDLE_LIMIT, MAX_INPUT};
use crate::api::authority::authorize_request_or_fault;
use crate::storage::surreal::local_accounts::LocalSessionContext;
use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
use crate::terminal::runtime::{HandsError, Held, Login, ModelSession, Returned, TerminalRuntime};
use crate::AppState;

/// Longest wait of one output request. Short, because its answer also tells who has the terminal.
const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Clone)]
struct Models {
    state: AppState,
    runtime: TerminalRuntime,
    /// By login and workspace. Each look at the rights writes an audit entry, and a terminal is read many times a
    /// second, so an answer holds for [`CHECK_EVERY`]. A takeover always looks again.
    rights: Arc<Mutex<HashMap<(String, String), (Instant, Allowed)>>>,
    /// The terminals that a person has now.
    turns: Arc<Mutex<HashMap<String, Arc<Turn>>>>,
}

/// What a login may do with the terminals of models in a workspace.
#[derive(Clone, Copy)]
struct Allowed {
    read: bool,
    take_over: bool,
}

#[derive(Clone, Copy, Serialize)]
struct Rights {
    watch: bool,
    take_over: bool,
}

struct Turn {
    login: String,
    number: u64,
    last_seen: Mutex<Instant>,
    commands: Mutex<command_log::Scan>,
}

pub fn routes(state: AppState, runtime: TerminalRuntime) -> Router {
    let models = Models { state, runtime, rights: Arc::default(), turns: Arc::default() };
    let one = "/workspaces/:workspace_id/model-terminals/:terminal_id";
    Router::new()
        .route("/workspaces/:workspace_id/model-terminals", get(list))
        .route(&format!("{one}/output"), get(output))
        .route(&format!("{one}/input"), post(input))
        .route(&format!("{one}/take-over"), post(take_over))
        .route(&format!("{one}/give-back"), post(give_back))
        .with_state(models)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn refused(error: HandsError) -> Refusal {
    match error {
        HandsError::NotYourTurn => (StatusCode::CONFLICT, Json(json!({"error": "not_your_turn"}))),
        error => super::failed(error),
    }
}

/// Who has the terminal, as this login may know it. Others are not named.
fn hands(held: &Held, context: &LocalSessionContext) -> Value {
    let holder = match &held.holder {
        None => json!("model"),
        Some(login) if login.session_id == context.session_id => json!("you"),
        Some(login) if login.account_id == context.identity.account_id => {
            json!({"person": "another sign-in of this account"})
        }
        Some(_) => json!({"person": "another account"}),
    };
    json!({"holder": holder, "turn": held.turn, "record": held.record})
}

impl Allowed {
    fn on(self, session: &ModelSession, context: &LocalSessionContext) -> Rights {
        let own = session
            .info
            .binding
            .opened_for
            .as_ref()
            .is_some_and(|opened_for| opened_for.owner_account_id.to_string() == context.identity.account_id);
        Rights { watch: self.take_over || (self.read && own), take_over: self.take_over }
    }
}

impl Models {
    /// Asks the rights store. An error is a fault of the store, not a missing right.
    async fn look_up(&self, headers: &HeaderMap, workspace_id: &str) -> Result<Allowed, Refusal> {
        let holds = |capability, action| async move {
            match authorize_request_or_fault(
                "model_terminal",
                &self.state,
                headers,
                capability,
                ResourceKind::Workspace,
                workspace_id,
                action,
            )
            .await
            {
                Ok(_) => Ok(true),
                Err((StatusCode::FORBIDDEN, _)) => Ok(false),
                Err(fault) => Err(fault),
            }
        };
        // The same right as for opening a terminal.
        let take_over = holds("fs.write", ResourceAction::Create).await?;
        Ok(Allowed { take_over, read: take_over || holds("fs.read", ResourceAction::Read).await? })
    }

    async fn allowed(&self, headers: &HeaderMap, login: &str, workspace_id: &str) -> Result<Allowed, Refusal> {
        let key = (login.to_owned(), workspace_id.to_owned());
        let fresh = |at: &Instant| at.elapsed() < CHECK_EVERY;
        if let Some((_, allowed)) = lock(&self.rights).get(&key).filter(|(at, _)| fresh(at)) {
            return Ok(*allowed);
        }
        let allowed = self.look_up(headers, workspace_id).await?;
        let mut rights = lock(&self.rights);
        rights.retain(|_, (at, _)| fresh(at));
        rights.insert(key, (Instant::now(), allowed));
        Ok(allowed)
    }

    /// The terminal and what this login may do with it. One that it may not watch does not exist for it.
    async fn find(
        &self,
        headers: &HeaderMap,
        workspace_id: &str,
        terminal_id: &str,
    ) -> Result<(ModelSession, LocalSessionContext, Rights), Refusal> {
        let context = person(&self.state, headers).await?;
        let allowed = self.allowed(headers, &context.session_id, workspace_id).await?;
        let session = self.session(workspace_id, terminal_id).ok_or_else(unknown)?;
        let rights = allowed.on(&session, &context);
        if !rights.watch {
            return Err(unknown());
        }
        Ok((session, context, rights))
    }

    fn session(&self, workspace_id: &str, terminal_id: &str) -> Option<ModelSession> {
        self.runtime.model_sessions(workspace_id).into_iter().find(|session| session.info.session_id == terminal_id)
    }

    /// Notes that the holder still reads the terminal.
    fn seen(&self, terminal_id: &str, login: &str) {
        if let Some(turn) = lock(&self.turns).get(terminal_id).filter(|turn| turn.login == login) {
            *lock(&turn.last_seen) = Instant::now();
        }
    }

    /// Records what the person entered at a prompt that reports its commands.
    async fn record_commands(&self, session: &ModelSession, turn: &Turn) {
        let lines = lock(&turn.commands).read(&session.pty);
        for line in lines {
            self.runtime.record_typed_command(&session.info.session_id, &line).await;
        }
    }

    async fn return_to_model(
        &self,
        session: &ModelSession,
        login: &str,
        number: u64,
        reason: Returned,
    ) -> Result<Held, HandsError> {
        let id = &session.info.session_id;
        let turn = lock(&self.turns).get(id).filter(|turn| turn.login == login && turn.number == number).cloned();
        if let Some(turn) = turn {
            self.record_commands(session, &turn).await;
        }
        let held = self.runtime.give_back(session, login, number, reason).await?;
        let mut turns = lock(&self.turns);
        if turns.get(id).is_some_and(|turn| turn.number == number) {
            turns.remove(id);
        }
        Ok(held)
    }

    /// Gives the terminal back when the person is gone, and repeats a return that could not be recorded.
    fn watch(&self, workspace_id: String, terminal_id: String, turn: Arc<Turn>, headers: HeaderMap) {
        let models = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(CHECK_EVERY).await;
                let session = models.session(&workspace_id, &terminal_id);
                let held = session.map(|session| (session.hands.held(), session));
                let Some((held, session)) = held.filter(|(held, _)| held.is_of(&turn.login, turn.number)) else {
                    let mut turns = lock(&models.turns);
                    if turns.get(&terminal_id).is_some_and(|now| Arc::ptr_eq(now, &turn)) {
                        turns.remove(&terminal_id);
                    }
                    return;
                };
                models.record_commands(&session, &turn).await;
                let unread = lock(&turn.last_seen).elapsed() > IDLE_LIMIT;
                let reason = if held.returning.is_some() {
                    held.returning
                } else if login_over(&models.state, &headers, &turn.login).await {
                    Some(Returned::SignedOut)
                } else if unread {
                    Some(Returned::NotRead)
                } else {
                    // A fault of the store takes no right away.
                    let allowed = models.allowed(&headers, &turn.login, &workspace_id).await;
                    allowed.is_ok_and(|allowed| !allowed.take_over).then_some(Returned::RightWithdrawn)
                };
                if let Some(reason) = reason {
                    if let Err(error) = models.return_to_model(&session, &turn.login, turn.number, reason).await {
                        tracing::warn!(target: "handshake_core::terminal", %error, "return to the model");
                    }
                }
            }
        });
    }
}

async fn list(
    State(models): State<Models>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, Refusal> {
    let context = person(&models.state, &headers).await?;
    let allowed = models.allowed(&headers, &context.session_id, &workspace_id).await?;
    if !allowed.read {
        return Err(crate::api::authority::constant_denial());
    }
    let terminals: Vec<Value> = models
        .runtime
        .model_sessions(&workspace_id)
        .iter()
        .filter_map(|session| {
            let rights = allowed.on(session, &context);
            let (rows, cols) = session.size;
            rights.watch.then(|| {
                json!({
                    "terminal_id": session.info.session_id,
                    "title": session.info.title.as_deref().unwrap_or_default(),
                    "model": session.info.binding.instance_id.as_deref().unwrap_or_default(),
                    "rows": rows,
                    "cols": cols,
                    "rights": rights,
                    "hands": hands(&session.hands.held(), &context),
                    "exit_code": session.info.exit_code,
                })
            })
        })
        .collect();
    Ok(Json(json!({"terminals": terminals})))
}

async fn output(
    State(models): State<Models>,
    Path((workspace_id, terminal_id)): Path<(String, String)>,
    Query(query): Query<OutputQuery>,
    headers: HeaderMap,
) -> Result<Json<Value>, Refusal> {
    let (session, context, rights) = models.find(&headers, &workspace_id, &terminal_id).await?;
    models.seen(&terminal_id, &context.session_id);
    let wait = std::time::Duration::from_millis(query.wait_ms).min(MAX_WAIT);
    let read = super::read(&session.pty, query.since, wait).await;
    models.seen(&terminal_id, &context.session_id);
    let (rows, cols) = session.size;
    Ok(Json(json!({
        "data": base64::engine::general_purpose::STANDARD.encode(models.runtime.for_watchers(&session.pty, &read.bytes, read.next)),
        "next": read.next,
        "skipped": read.skipped,
        "exit_code": read.exit_code,
        "busy": false,
        "rows": rows,
        "cols": cols,
        "rights": rights,
        "hands": hands(&session.hands.held(), &context),
    })))
}

#[derive(Deserialize)]
struct InputRequest {
    turn: u64,
    text: String,
}

async fn input(
    State(models): State<Models>,
    Path((workspace_id, terminal_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<InputRequest>,
) -> Result<StatusCode, Refusal> {
    let (session, context, rights) = models.find(&headers, &workspace_id, &terminal_id).await?;
    if !rights.take_over {
        return Err(crate::api::authority::constant_denial());
    }
    if request.text.len() > MAX_INPUT {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"error": "input_too_large"}))));
    }
    tokio::task::spawn_blocking(move || {
        session.hands.holder_types(&session.pty, &context.session_id, request.turn, request.text.as_bytes())
    })
    .await
    .map_err(super::failed)?
    .map_err(refused)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct HandsRequest {
    turn: u64,
}

async fn take_over(
    State(models): State<Models>,
    Path((workspace_id, terminal_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<HandsRequest>,
) -> Result<Json<Value>, Refusal> {
    let (session, context, _) = models.find(&headers, &workspace_id, &terminal_id).await?;
    if !models.look_up(&headers, &workspace_id).await?.take_over {
        return Err(crate::api::authority::constant_denial());
    }
    // To its end, also when the app stops waiting: otherwise nobody would watch over this turn.
    tokio::spawn(async move {
        let login = Login {
            account_id: context.identity.account_id.clone(),
            principal_id: context.identity.principal_id.clone(),
            session_id: context.session_id.clone(),
        };
        let commands = Mutex::new(command_log::Scan::from_now(&session.pty));
        let held = models.runtime.take_over(&session, login, request.turn).await.map_err(refused)?;
        let turn = Arc::new(Turn {
            login: context.session_id.clone(),
            number: held.turn,
            last_seen: Mutex::new(Instant::now()),
            commands,
        });
        lock(&models.turns).insert(terminal_id.clone(), Arc::clone(&turn));
        models.watch(workspace_id, terminal_id, turn, headers);
        Ok(Json(json!({"hands": hands(&held, &context)})))
    })
    .await
    .map_err(super::failed)?
}

/// Needs no right beyond having the terminal: who lost the right may still give it back.
async fn give_back(
    State(models): State<Models>,
    Path((workspace_id, terminal_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<HandsRequest>,
) -> Result<Json<Value>, Refusal> {
    let context = person(&models.state, &headers).await?;
    let session = models.session(&workspace_id, &terminal_id).ok_or_else(unknown)?;
    if !session.hands.held().is_of(&context.session_id, request.turn) {
        return Err(unknown());
    }
    let held = models
        .return_to_model(&session, &context.session_id, request.turn, Returned::GivenBack)
        .await
        .map_err(refused)?;
    Ok(Json(json!({"hands": hands(&held, &context)})))
}
