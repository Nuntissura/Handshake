//! Native requests carry the session and channel binding. Browser messages never can.
use super::knowledge_crdt::KnowledgeAccount;
use crate::{
    knowledge_ingestion::engine::{IngestionContext, IngestionEngine, RootRegistrationRequest},
    storage::{
        knowledge::{KnowledgeIndexingEligibility, KnowledgeRootKind, KnowledgeStore},
        surreal::{resource_authority::ResourceAction, SurrealDatabase},
    },
    AppState,
};
use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use handshake_companion::{Capture, Destination, Operation, Receiver, Refusal};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    workspace_id: String,
    approve_external_import: bool,
    pairing: uuid::Uuid,
}

#[derive(PartialEq)]
struct Authority {
    root_id: String,
    policy_version: i64,
    read_policy_version: i64,
    session: String,
    principal: String,
    account: String,
    space: String,
    profile: String,
    read_grant: String,
    write_grant: String,
    resource: String,
}

struct NativeReceiver {
    state: AppState,
    headers: HeaderMap,
    target: Target,
    authority: Authority,
    destination: Destination,
    revoked: Arc<std::sync::atomic::AtomicBool>,
}

struct Lease {
    session: String,
    pairing: uuid::Uuid,
    operation: Option<Operation>,
    expires: Instant,
    revoked: Arc<std::sync::atomic::AtomicBool>,
}
static LEASES: OnceLock<Mutex<Vec<Lease>>> = OnceLock::new();

fn engine(state: &AppState) -> IngestionEngine {
    IngestionEngine::from_database(Arc::new(SurrealDatabase::new(state.surreal.clone())))
}

async fn authorize(
    state: &AppState,
    headers: &HeaderMap,
    target: &Target,
    register: bool,
) -> Result<(Authority, KnowledgeAccount, KnowledgeAccount, Destination), Refusal> {
    let read = KnowledgeAccount::workspace(
        state,
        headers,
        &target.workspace_id,
        ResourceAction::Read,
        "memory.read",
    )
    .await
    .map_err(|_| Refusal::Changed)?;
    let write = KnowledgeAccount::workspace(
        state,
        headers,
        &target.workspace_id,
        ResourceAction::Create,
        "memory.propose",
    )
    .await
    .map_err(|_| Refusal::Changed)?;
    let a = &write.authority;
    if a.actor_kind != "operator"
        || a.session_id != read.authority.session_id
        || a.resource_id != read.authority.resource_id
        || a.delegation_chain.len() > 1
    {
        return Err(Refusal::Changed);
    }
    use sha2::{Digest, Sha256};
    let identity =
        serde_json::to_vec(&(&a.account_id, &a.access_space_id)).map_err(|_| Refusal::Invalid)?;
    let path = format!(
        "imports/browser-companion/{}",
        hex::encode(Sha256::digest(identity))
    );
    let ingestion = engine(state);
    let roots = read
        .run(
            state,
            ingestion
                .knowledge()
                .list_knowledge_source_roots(&target.workspace_id),
        )
        .await
        .map_err(|_| Refusal::Changed)?;
    let root = match roots.into_iter().find(|r| r.repo_relative_path == path) {
        Some(root) => root,
        None if register && target.approve_external_import => {
            let ctx = IngestionContext {
                actor: write.session_actor(),
                kernel_task_run_id: a.decision_id.clone(),
                session_run_id: a.session_id.clone(),
                correlation_id: Some(a.decision_id.clone()),
            };
            let request = RootRegistrationRequest {
                workspace_id: target.workspace_id.clone(),
                display_name: "Browser selections".into(),
                root_kind: KnowledgeRootKind::ExternalImport,
                repo_relative_path: path,
                file_allowlist_policy: json!({"include":["*.json"],"exclude":[]}),
                operator_approved: target.approve_external_import,
            };
            write
                .run(state, ingestion.register_root(&ctx, request))
                .await
                .map_err(|_| Refusal::Changed)?
                .0
        }
        None => return Err(Refusal::Changed),
    };
    if root.workspace_id != target.workspace_id
        || root.root_kind != KnowledgeRootKind::ExternalImport
        || root.indexing_eligibility != KnowledgeIndexingEligibility::Eligible
        || root.display_name != "Browser selections"
    {
        return Err(Refusal::Changed);
    }
    let authority = Authority {
        root_id: root.root_id,
        policy_version: a.policy_version,
        read_policy_version: read.authority.policy_version,
        session: a.session_id.clone(),
        principal: a.principal_id.clone(),
        account: a.account_id.clone(),
        space: a.access_space_id.clone(),
        profile: a.capability_profile_id.clone(),
        resource: a.resource_id.clone(),
        read_grant: read
            .authority
            .record_user_scope
            .grant_id
            .clone()
            .ok_or(Refusal::Changed)?,
        write_grant: a
            .record_user_scope
            .grant_id
            .clone()
            .ok_or(Refusal::Changed)?,
    };
    let workspace = read
        .run(state, state.storage.get_workspace(&target.workspace_id))
        .await
        .map_err(|_| Refusal::Changed)?
        .ok_or(Refusal::Changed)?;
    if workspace.id != target.workspace_id || workspace.name.trim().is_empty() {
        return Err(Refusal::Changed);
    }
    let destination = Destination {
        // The store allocates the import root once. It survives a restart and
        // differs across independently provisioned copies of the same workspace.
        instance: hex::encode(Sha256::digest(
            serde_json::to_vec(&(
                "handshake.desktop.v1",
                &authority.root_id,
                &authority.resource,
                &authority.principal,
                &authority.space,
                authority.policy_version,
                authority.read_policy_version,
            ))
            .map_err(|_| Refusal::Invalid)?,
        )),
        account: a.account_id.clone(),
        persona: format!("{} · {}", a.capability_profile_id, a.access_space_id),
        project: workspace.id,
        name: workspace.name,
    };
    Ok((authority, read, write, destination))
}

impl NativeReceiver {
    async fn revalidate(&self) -> Result<(KnowledgeAccount, KnowledgeAccount), Refusal> {
        let (authority, read, write, destination) =
            authorize(&self.state, &self.headers, &self.target, false).await?;
        if self.revoked.load(std::sync::atomic::Ordering::Acquire)
            || authority != self.authority
            || destination != self.destination
        {
            return Err(Refusal::Changed);
        }
        Ok((read, write))
    }
}

impl Receiver for NativeReceiver {
    async fn destination(&self) -> Result<Destination, Refusal> {
        self.revalidate().await?;
        Ok(self.destination.clone())
    }
    async fn lookup(&self, capture: &Operation) -> Result<Option<String>, Refusal> {
        let (read, _) = self.revalidate().await?;
        let result = read
            .run(
                &self.state,
                engine(&self.state).lookup_companion(
                    &self.authority.root_id,
                    &self.destination,
                    capture,
                ),
            )
            .await?;
        if result.is_some() {
            let mut leases = LEASES
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .map_err(|_| Refusal::Changed)?;
            let lease = leases
                .iter_mut()
                .find(|l| {
                    l.session == self.authority.session
                        && l.pairing == self.target.pairing
                        && !l.revoked.load(std::sync::atomic::Ordering::Acquire)
                })
                .ok_or(Refusal::Changed)?;
            lease.operation = Some(capture.clone());
        }
        Ok(result)
    }
    async fn save(
        &self,
        capture: &Capture,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), Refusal> {
        let (_, write) = self.revalidate().await?;
        let ctx = IngestionContext {
            actor: write.session_actor(),
            kernel_task_run_id: capture.id.clone(),
            session_run_id: write.session_id().to_owned(),
            correlation_id: Some(capture.id.clone()),
        };
        write
            .run(
                &self.state,
                engine(&self.state).save_companion(
                    &ctx,
                    &self.authority.root_id,
                    &self.destination,
                    capture,
                    &self.revoked,
                    cancelled,
                    self.target.pairing,
                ),
            )
            .await
    }
}

type Denial = (StatusCode, Json<Value>);

fn replace_lease(
    session: String,
    pairing: uuid::Uuid,
    new: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<(), Denial> {
    let mut leases = LEASES
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .map_err(|_| super::authority::constant_denial())?;
    if pairing.get_version_num() != 7 {
        return Err(super::authority::constant_denial());
    }
    leases.retain(|entry| entry.expires > Instant::now());
    if let Some(entry) = leases.iter().find(|e| e.session == session) {
        if new.is_some() && entry.pairing >= pairing {
            return Err(super::authority::constant_denial());
        }
        if new.is_none() && entry.pairing > pairing {
            return Ok(());
        }
    }
    leases.retain(|entry| {
        if entry.session == session {
            entry
                .revoked
                .store(true, std::sync::atomic::Ordering::Release);
            return false;
        }
        true
    });
    // Keep an expired capability's generation so a late pair cannot undo a revocation.
    leases.push(Lease {
        session,
        pairing,
        operation: None,
        expires: Instant::now() + Duration::from_secs(300),
        revoked: new.unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(true))),
    });
    Ok(())
}

async fn pair(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(target): Json<Target>,
) -> Result<impl axum::response::IntoResponse, Denial> {
    let denied = super::authority::constant_denial;
    if headers.contains_key(header::ORIGIN) || !target.approve_external_import {
        return Err(denied());
    }
    let mut native = HeaderMap::new();
    for name in [
        "x-hsk-session-token",
        super::stage::HSK_HEADER_CHANNEL_BINDING_TOKEN,
    ] {
        let mut value = headers.get(name).ok_or_else(denied)?.clone();
        value.set_sensitive(true);
        native.insert(name, value);
    }
    let (authority, _, _, destination) = authorize(&state, &native, &target, true)
        .await
        .map_err(|_| denied())?;
    let root_id = authority.root_id.clone();
    let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    replace_lease(
        authority.session.clone(),
        target.pairing,
        Some(revoked.clone()),
    )?;
    let code = handshake_companion::pair(NativeReceiver {
        state,
        headers: native,
        target,
        authority,
        destination: destination.clone(),
        revoked,
    })
    .await
    .map_err(|_| denied())?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"code":code,"root_id":root_id,"destination":destination,"expires_in":300})),
    ))
}

async fn revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(target): Json<Target>,
) -> Result<StatusCode, Denial> {
    let account = KnowledgeAccount::workspace(
        &state,
        &headers,
        &target.workspace_id,
        ResourceAction::Read,
        "memory.read",
    )
    .await?;
    replace_lease(account.session_id().to_owned(), target.pairing, None)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn operation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(target): Json<Target>,
) -> Result<impl axum::response::IntoResponse, Denial> {
    let denied = super::authority::constant_denial;
    let (authority, read, _, destination) = authorize(&state, &headers, &target, false)
        .await
        .map_err(|_| denied())?;
    let op = LEASES
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .map_err(|_| denied())?
        .iter()
        .find(|l| {
            l.session == authority.session
                && l.pairing == target.pairing
                && l.expires > Instant::now()
        })
        .and_then(|l| l.operation.clone());
    let receipt = if let Some(op) = op {
        read.run(
            &state,
            engine(&state).lookup_companion(&authority.root_id, &destination, &op),
        )
        .await
        .map_err(|_| denied())?
    } else {
        None
    };
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"receipt":receipt})),
    ))
}

pub fn routes(state: AppState) -> Router {
    Router::new()
        .route("/companion/operation", post(operation))
        .route("/companion/pair", post(pair))
        .route("/companion/revoke", post(revoke))
        .with_state(state)
}
