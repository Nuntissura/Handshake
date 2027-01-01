//! The clean-up after a crash. A program that was killed leaves its lanes open and its clean-up receipts pending, and
//! the login that started them can never come back. The next login of the same person in the same workspace ends them.
//!
//! One interrupted session takes three steps:
//! 1. The end of the lane and the receipt that takes it over, in one transaction of the acting login.
//! 2. The two terminal events of the session, stored by the program under the earlier login.
//! 3. The receipt as `completed`, by the acting login. The rules take it only when both events are stored.
//!
//! A break between two steps loses nothing: the receipt is still pending, and the next pass goes on there. The program
//! reads the rows and chooses the end. The rules of the purpose `lane_cleanup` prove every write again from stored
//! rows, and the acting login must be able to read a lane itself to end it.

use std::sync::Mutex;

use chrono::SecondsFormat;
use futures::future::BoxFuture;
use serde_json::Map;

use super::*;
use crate::process_ledger::ReclaimResourceScope;
use crate::storage::surreal::{
    current_record_user_scope, lane_process_reference, record_key, row_of_an_earlier_login, row_with_key,
    rows_of_earlier_logins, stop_facts, stop_proves_process_end, with_model_lane_operation, write_clean_up,
    CleanUpWrite, CleanUpWriteError, ContextCoordinationPurpose, EarlierRow, SurrealProcessLedgerStore,
    SurrealSwarmOutboxError, SurrealSwarmOutboxStore, ROWS_PER_PAGE,
};
use crate::swarm_orchestration::coordinator::parse_routing_model_instance_id;
use crate::swarm_orchestration::events::{FlightRecorderSwarmSink, SwarmEvent, SwarmEventSink};
use crate::swarm_orchestration::state::ModelSessionState;

const LOG: &str = "handshake_core::session_clean_up";
/// The longest time for one session in one pass, so that one that hangs does not hold up the others.
const SESSION_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);
/// The pause between two pages of the search, so that a store with many lanes stays usable.
const PAGE_PAUSE: std::time::Duration = std::time::Duration::from_secs(1);
/// The longest time for all words of one answer of the list.
const WORDS_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
/// As many waiting terminal events as the coordinator allows.
const OUTBOX_CAPACITY: usize = 1024;

/// A step of the acting login: the receipt after it, or the word why the session stays as it is.
pub(crate) type StepResult = Result<PendingReceipt, &'static str>;

/// The login that cleans up. It checks its right again before every step.
pub(crate) trait LoginAuthority: Send + Sync {
    /// Runs `step` as this login with the right to create in the workspace. `None` when that right ended; then nothing
    /// of `step` ran.
    fn run<'a>(&'a self, step: BoxFuture<'a, StepResult>) -> BoxFuture<'a, Option<StepResult>>;

    /// Asked before every session. The one that is being ended is finished first.
    fn stopped(&self) -> bool {
        false
    }
}

/// A clean-up receipt that is not completed, as it is stored or as it will be.
#[derive(Clone, Debug)]
pub(crate) struct PendingReceipt {
    name: String,
    run_id: String,
    version: i64,
    /// With `closed_by`.
    body: Map<String, Value>,
}

/// An open lane, a pending receipt, or both, of one interrupted session.
#[derive(Clone, Debug)]
struct InterruptedSession {
    /// The five ids of the login that started it.
    scope: SurrealModelLaneScope,
    process_uuid: Uuid,
    instance_id: String,
    lane_id: Option<String>,
    receipt: Option<String>,
}

/// The stored STOP of a process that ended together with its program.
#[derive(Clone, Debug)]
struct ProvenStop {
    stopped_at: DateTime<Utc>,
    word: String,
    exit_code: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassEnd {
    /// Nothing is left that another pass could end.
    Done,
    /// Some sessions wait, for example until their program was seen dead twice.
    Waiting,
    /// The acting login lost its right, or the caller stopped the pass.
    LoginEnded,
}

pub(crate) struct SessionCleanUp {
    storage: SurrealStorage,
    processes: SurrealProcessLedgerStore,
    acting: ExactResourceScopeAttribution,
    /// The running program, for the log.
    runtime_instance: Uuid,
    waiting: Vec<(InterruptedSession, &'static str)>,
    /// The record keys of those that no pass can end.
    kept: Vec<(String, &'static str)>,
    pub(crate) closed: usize,
}

/// The word of a session that has not been tried, or whose login ended before it was closed.
const NEXT_SIGN_IN: &str = "next_sign_in";

/// The stored receipt, with whether its last event names a right; the stored lane with its anchor; the version of the lane.
type StoredSession =
    (Option<(PendingReceipt, DurableSessionCleanupReceipt, bool)>, Option<(ModelLaneRecord, Option<String>)>, i64);

/// Why each of these open lanes is still open, by the key of its row. The caller names only lanes that the rules of the
/// list showed to its login. A login cannot read the proofs, so a task of its own reads them as the program. Nothing but
/// the words leaves it.
pub(crate) async fn why_open(
    storage: SurrealStorage,
    acting: ExactResourceScopeAttribution,
    lanes: Vec<String>,
) -> BTreeMap<String, &'static str> {
    if lanes.is_empty() {
        return BTreeMap::new();
    }
    let with_every_proof = if storage.session_clean_up_works() { "waiting" } else { NEXT_SIGN_IN };
    let deadline = tokio::time::Instant::now() + WORDS_LIMIT;
    let read = tokio::spawn(async move {
        // It writes nothing, so its log names no program.
        let reader = SessionCleanUp::new(storage, acting, Uuid::nil());
        let mut words = BTreeMap::new();
        for lane in lanes {
            let word = match tokio::time::timeout_at(deadline, reader.proven(&lane)).await {
                Ok(Ok(()) | Err("changed")) => with_every_proof,
                Ok(Err(word)) => word,
                Err(_) => "store_error",
            };
            words.insert(lane, word);
        }
        words
    });
    read.await.unwrap_or_default()
}

fn stored_scope(login: &ExactResourceScopeAttribution) -> SurrealModelLaneScope {
    SurrealModelLaneScope {
        owner_account_id: login.owner_account_id.to_string(),
        actor_principal_id: login.actor_principal_id.to_string(),
        authenticated_session_id: login.authenticated_session_id.to_string(),
        access_space_id: login.access_space_id.to_string(),
        workspace_id: login.workspace_id.as_str().to_owned(),
    }
}

fn text(body: &Value, field: &str) -> String {
    body.get(field).and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn lane_record_row(row: EarlierRow) -> SurrealModelLaneRecord {
    SurrealModelLaneRecord {
        aggregate_id: row.aggregate_id,
        run_id: row.run_id,
        idempotency_key: row.idempotency_key,
        record_json: row.record_json,
        event_id: row.event_id,
        event_seq: row.event_seq,
        event_stream_version: row.event_stream_version,
        transaction_seq: row.transaction_seq,
    }
}

impl SessionCleanUp {
    fn new(storage: SurrealStorage, acting: ExactResourceScopeAttribution, runtime_instance: Uuid) -> Self {
        Self {
            processes: SurrealProcessLedgerStore::new(storage.clone()),
            storage,
            acting,
            runtime_instance,
            waiting: Vec::new(),
            kept: Vec::new(),
            closed: 0,
        }
    }

    /// Finds what earlier logins of the person of `acting` left behind. The caller checks first that `acting` has a
    /// live right to create in its workspace.
    pub(crate) async fn find(
        storage: SurrealStorage,
        acting: ExactResourceScopeAttribution,
        runtime_instance: Uuid,
    ) -> Result<Self, SurrealStorageError> {
        let scope = stored_scope(&acting);
        let mut found = Self::new(storage, acting, runtime_instance);
        let mut sessions = Vec::new();
        let mut receipts = Vec::new();
        let mut after = 0;
        loop {
            let rows = rows_of_earlier_logins(&found.storage, &scope, after).await?;
            let last = rows.len() < ROWS_PER_PAGE;
            for row in rows {
                after = row.event_seq;
                let earlier = SurrealModelLaneScope {
                    authenticated_session_id: row.authenticated_session_id.clone(),
                    ..scope.clone()
                };
                if row.record_kind == SurrealRecordKind::Lane.as_str() {
                    match open_lane(&row, earlier.clone()) {
                        Ok(session) => sessions.extend(session),
                        Err(word) => found.keep(SurrealRecordKind::Lane, &row.aggregate_id, &earlier, word),
                    }
                } else {
                    let name = row.aggregate_id.clone();
                    match pending_receipt(row) {
                        Ok(receipt) => receipts.extend(receipt.map(|receipt| (earlier, name, receipt))),
                        Err(word) => found.keep(SurrealRecordKind::SessionCleanupReceipt, &name, &earlier, word),
                    }
                }
            }
            if last {
                break;
            }
            tokio::time::sleep(PAGE_PAUSE).await;
        }
        for (earlier, name, receipt) in receipts {
            let lane = sessions.iter_mut().find(|session| {
                session.scope == earlier
                    && session.process_uuid == receipt.process_uuid
                    && (receipt.lane_id.is_none() || receipt.lane_id == session.lane_id)
            });
            match lane {
                Some(session) => session.receipt = Some(name),
                None => sessions.push(InterruptedSession {
                    scope: earlier,
                    process_uuid: receipt.process_uuid,
                    instance_id: receipt.instance_id,
                    lane_id: receipt.lane_id,
                    receipt: Some(name),
                }),
            }
        }
        found.waiting = sessions.into_iter().map(|session| (session, NEXT_SIGN_IN)).collect();
        Ok(found)
    }

    /// Tries every waiting session once. A session that cannot be ended does not hold up the others.
    pub(crate) async fn pass(&mut self, login: &dyn LoginAuthority) -> PassEnd {
        let mut sessions = std::mem::take(&mut self.waiting).into_iter();
        while let Some((session, _)) = sessions.next() {
            let ended = if login.stopped() {
                None
            } else {
                let ended = tokio::time::timeout(SESSION_LIMIT, self.end_session(&session, login)).await;
                ended.unwrap_or(Some(Err("time_limit")))
            };
            match ended {
                None => {
                    self.waiting.push((session, NEXT_SIGN_IN));
                    self.waiting.extend(sessions);
                    return PassEnd::LoginEnded;
                }
                Some(Ok(_)) => self.closed += 1,
                Some(Err(word)) => self.waiting.push((session, word)),
            }
        }
        if self.waiting.is_empty() { PassEnd::Done } else { PassEnd::Waiting }
    }

    /// The last lines of the log: why each other session stays open, and how many all passes ended.
    pub(crate) fn log_summary(&self, outcome: &'static str, closed: usize) {
        let waiting = self.waiting.iter().map(|(session, word)| {
            let (kind, name) = match (&session.lane_id, &session.receipt) {
                (Some(lane), _) => (SurrealRecordKind::Lane, lane.as_str()),
                (None, receipt) => (SurrealRecordKind::SessionCleanupReceipt, receipt.as_deref().unwrap_or_default()),
            };
            (record_key(kind, name, &session.scope), *word)
        });
        let mut open = BTreeMap::<&'static str, usize>::new();
        for (record, word) in self.kept.iter().cloned().chain(waiting) {
            *open.entry(word).or_default() += 1;
            tracing::info!(target: LOG, %record, word, "an interrupted session stays open");
        }
        tracing::info!(
            target: LOG, outcome, closed, ?open, workspace_id = self.acting.workspace_id.as_str(),
            acting_session_id = %self.acting.authenticated_session_id, runtime_instance = %self.runtime_instance,
            "the clean-up of interrupted sessions ended"
        );
    }

    fn keep(&mut self, kind: SurrealRecordKind, name: &str, scope: &SurrealModelLaneScope, word: &'static str) {
        self.kept.push((record_key(kind, name, scope), word));
    }

    async fn end_session(&self, session: &InterruptedSession, login: &dyn LoginAuthority) -> Option<StepResult> {
        let receipt = match self.end_lane(session, login).await {
            Some(Ok(receipt)) => receipt,
            other => return other,
        };
        if let Err(word) = self.store_events(session, &receipt).await {
            return Some(Err(word));
        }
        login
            .run(Box::pin(with_model_lane_operation(
                ContextCoordinationPurpose::LaneCleanup,
                self.complete_receipt(session, receipt),
            )))
            .await
    }

    async fn stored_row(
        &self,
        session: &InterruptedSession,
        kind: SurrealRecordKind,
        name: Option<&str>,
    ) -> Result<Option<EarlierRow>, &'static str> {
        match name {
            Some(name) => {
                row_of_an_earlier_login(&self.storage, kind, name, &session.scope).await.map_err(|_| "store_error")
            }
            None => Ok(None),
        }
    }

    async fn stored_session(&self, session: &InterruptedSession) -> Result<StoredSession, &'static str> {
        let receipt =
            self.stored_row(session, SurrealRecordKind::SessionCleanupReceipt, session.receipt.as_deref()).await?;
        let lane = self.stored_row(session, SurrealRecordKind::Lane, session.lane_id.as_deref()).await?;
        let version = lane.as_ref().map_or(0, |lane| lane.event_stream_version);
        Ok((receipt.map(stored_receipt).transpose()?, lane.map(stored_lane).transpose()?, version))
    }

    /// Asks for the open lane of this row what a pass asks before it ends one, and writes nothing.
    async fn proven(&self, record_id: &str) -> Result<(), &'static str> {
        let row = row_with_key(&self.storage, record_id.to_owned()).await.map_err(|_| "store_error")?.ok_or("changed")?;
        let scope = SurrealModelLaneScope {
            authenticated_session_id: row.authenticated_session_id.clone(),
            ..stored_scope(&self.acting)
        };
        let mut session = open_lane(&row, scope)?.ok_or("changed")?;
        session.receipt = Some(cleanup_receipt_aggregate_id(&session.instance_id, session.process_uuid));
        let (receipt, lane, version) = self.stored_session(&session).await?;
        let choice = choose_cleanup(
            session.process_uuid,
            lane.as_ref().map(|(lane, _)| (lane, version)),
            receipt.as_ref().map(|(_, receipt, revocation)| (receipt, *revocation)),
        );
        if let CleanupChoice::Keep(word) = choice {
            return Err(word);
        }
        self.proven_stop(&session).await.map(|_| ())
    }

    /// Step 1. A receipt that an earlier clean-up marked has it behind it.
    async fn end_lane(&self, session: &InterruptedSession, login: &dyn LoginAuthority) -> Option<StepResult> {
        let (receipt, lane, version) = match self.stored_session(session).await {
            Ok(stored) => stored,
            Err(word) => return Some(Err(word)),
        };
        let pending = receipt.as_ref().map(|(pending, ..)| pending.clone());
        if let Some(marked) = pending.as_ref().filter(|pending| pending.body.contains_key("closed_by")) {
            return Some(Ok(marked.clone()));
        }
        let choice = choose_cleanup(
            session.process_uuid,
            lane.as_ref().map(|(lane, _)| (lane, version)),
            receipt.as_ref().map(|(_, receipt, revocation)| (receipt, *revocation)),
        );
        if let CleanupChoice::Keep(word) = choice {
            return Some(Err(word));
        }
        let stop = match self.proven_stop(session).await {
            Ok(stop) => stop,
            Err(word) => return Some(Err(word)),
        };
        let lane = lane.as_ref().map(|(lane, anchor)| (lane, anchor, version));
        let step = with_model_lane_operation(
            ContextCoordinationPurpose::LaneCleanup,
            self.write_end(session, choice, lane, pending, stop),
        );
        let ended = login.run(Box::pin(step)).await;
        ended
    }

    /// The STOP of the process, when the process ended, its program is gone and no other process of the session runs.
    async fn proven_stop(&self, session: &InterruptedSession) -> Result<ProvenStop, &'static str> {
        let scope = ReclaimResourceScope::try_from_stored(
            &session.scope.owner_account_id,
            &session.scope.actor_principal_id,
            &session.scope.authenticated_session_id,
            &session.scope.workspace_id,
            &session.scope.access_space_id,
        )
        .map_err(|_| "row_damaged")?;
        let state = self
            .processes
            .session_process_state(&scope, session.process_uuid, session.instance_id.clone())
            .await
            .map_err(|_| "store_error")??;
        stop_proves_process_end(state.started_at, state.stopped_at, state.exit_code, state.stop_reason.as_deref())?;
        let stopped_at = state.stopped_at.ok_or("no_stop")?;
        let owner = state.owner.ok_or("owner_unknown")?;
        if state.sibling_open {
            return Err("open_sibling");
        }
        let facts = stop_facts(&self.storage, owner.runtime_instance_id, state.stop_reason)
            .await
            .map_err(|_| "store_error")?;
        if !facts.owner_seen_dead {
            return Err("owner_alive_or_unknown");
        }
        Ok(ProvenStop { stopped_at, word: facts.stop_word, exit_code: state.exit_code })
    }

    /// Runs as the acting login. Without a lane to end it writes nothing: the mark then comes with the last step.
    async fn write_end(
        &self,
        session: &InterruptedSession,
        choice: CleanupChoice<'_>,
        lane: Option<(&ModelLaneRecord, &Option<String>, i64)>,
        receipt: Option<PendingReceipt>,
        stop: ProvenStop,
    ) -> StepResult {
        let login = current_record_user_scope().ok_or("refused")?;
        let grant_id = login.grant_id.ok_or("no_write_right")?;
        let name = receipt.as_ref().map_or_else(
            || cleanup_receipt_aggregate_id(&session.instance_id, session.process_uuid),
            |receipt| receipt.name.clone(),
        );
        let mark = |cause: &str| {
            json!({
                "by": "session_clean_up",
                "cause": cause,
                "session_id": &login.session_id,
                "resource_id": &login.resource_id,
                "grant_id": &grant_id,
                "cleanup_receipt_id": &name,
                "process_uuid": session.process_uuid,
                "stopped_at": stop.stopped_at.to_rfc3339_opts(SecondsFormat::Nanos, true),
                "stop_reason": &stop.word,
                "exit_code": stop.exit_code,
            })
        };
        let (end, reason) = match choice {
            CleanupChoice::EndLane { end, reason } => (end, reason),
            CleanupChoice::EventsOnly { .. } => {
                let mut receipt = receipt.ok_or("changed")?;
                receipt.body.insert("closed_by".into(), mark("events_only"));
                return Ok(receipt);
            }
            CleanupChoice::Keep(word) => return Err(word),
        };
        let (lane, anchor, version) = lane.ok_or("lane_missing")?;
        let cause = if receipt.is_some() { "stored_end" } else { "end_not_recorded" };
        let mut ended =
            EndedLane::build(lane, anchor.clone(), &session.scope, end, reason).map_err(|_| "row_damaged")?;
        ended.payload["closed_by"] = mark(cause);
        let receipt = match receipt {
            Some(mut receipt) => {
                receipt.body.insert("status".into(), json!("cleanup_pending"));
                receipt.body.insert("last_error".into(), Value::Null);
                receipt.body.insert("closed_by".into(), mark(cause));
                receipt
            }
            None => PendingReceipt {
                body: Map::from_iter([
                    ("schema_id".to_owned(), json!("hsk.swarm_session_cleanup_receipt@1")),
                    ("instance_id".to_owned(), json!(&session.instance_id)),
                    ("lane_id".to_owned(), json!(&lane.lane_id)),
                    ("process_uuid".to_owned(), json!(session.process_uuid)),
                    ("terminal_event_id".to_owned(), json!(Uuid::now_v7())),
                    ("resource_evicted_event_id".to_owned(), json!(Uuid::now_v7())),
                    ("status".to_owned(), json!("cleanup_pending")),
                    ("terminal_state".to_owned(), json!("Failed")),
                    ("reason".to_owned(), json!(CRASHED_LANE_REASON)),
                    ("exit_code".to_owned(), json!(stop.exit_code.unwrap_or(-1))),
                    ("last_error".to_owned(), Value::Null),
                    ("closed_by".to_owned(), mark(cause)),
                ]),
                name: name.clone(),
                run_id: lane.run_id.clone(),
                version: 0,
            },
        };
        let lane_key = record_key(SurrealRecordKind::Lane, &lane.lane_id, &session.scope);
        let event_payload_json = json_text(&ended.payload)?;
        let lane_write = CleanUpWrite {
            record_id: lane_key.clone(),
            event_id: ended.event_id.clone(),
            record_kind: SurrealRecordKind::Lane.as_str().to_owned(),
            aggregate_id: lane.lane_id.clone(),
            run_id: lane.run_id.clone(),
            event_ledger_stream_id: Some(lane.event_ledger_stream_id.clone()),
            expected_event_stream_version: version,
            record_json: json_text(&ended.stored)?,
            event_payload_hash: hex::encode(Sha256::digest(event_payload_json.as_bytes())),
            event_payload_json,
            search_terms: Vec::new(),
            cleanup_lane: None,
            owner_account_id: session.scope.owner_account_id.clone(),
            actor_principal_id: session.scope.actor_principal_id.clone(),
            authenticated_session_id: session.scope.authenticated_session_id.clone(),
            access_space_id: session.scope.access_space_id.clone(),
            workspace_id: session.scope.workspace_id.clone(),
        };
        let receipt_write = receipt_write(session, &receipt, Some(lane_key.clone()))?;
        write_clean_up(&self.storage, vec![lane_write, receipt_write]).await.map_err(write_word)?;
        tracing::info!(
            target: LOG, lane = %lane_key, event_id = %ended.event_id, cause, process_uuid = %session.process_uuid,
            acting_session_id = %login.session_id, runtime_instance = %self.runtime_instance,
            "ended the lane of an interrupted session"
        );
        Ok(PendingReceipt { version: receipt.version + 1, ..receipt })
    }

    /// Step 2, as the program and outside the acting login: the events belong to the login that started the session.
    /// Both have the ids of the receipt, and a repeat gives the same text.
    async fn store_events(&self, session: &InterruptedSession, receipt: &PendingReceipt) -> Result<(), &'static str> {
        let body: DurableSessionCleanupReceipt =
            serde_json::from_value(Value::Object(receipt.body.clone())).map_err(|_| "row_damaged")?;
        let instance_id = parse_routing_model_instance_id(&body.instance_id).map_err(|_| "row_damaged")?;
        let event_id = Some(body.terminal_event_id);
        let (terminal_state, terminal) = match body.terminal_state.as_str() {
            "Completed" => (ModelSessionState::Completed, SwarmEvent::SessionCompleted { instance_id, event_id }),
            "Failed" => {
                (ModelSessionState::Failed, SwarmEvent::SessionFailed { instance_id, error: body.reason, event_id })
            }
            "Cancelled" => (
                ModelSessionState::Cancelled,
                SwarmEvent::SessionCancelled { instance_id, reason: body.reason, event_id },
            ),
            _ => return Err("row_damaged"),
        };
        let evicted = SwarmEvent::ResourceEvicted {
            instance_id,
            terminal_state,
            event_id: Some(body.resource_evicted_event_id),
        };
        let mut earlier = self.acting.clone();
        earlier.authenticated_session_id = AuthenticatedSessionRef::from_uuid(
            Uuid::parse_str(&session.scope.authenticated_session_id).map_err(|_| "row_damaged")?,
        );
        let built = Arc::new(Mutex::new(Vec::new()));
        let target = Arc::clone(&built);
        let sink = FlightRecorderSwarmSink::new_scoped(session.process_uuid, earlier.clone(), move |event| {
            target.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(event);
            Ok(())
        });
        sink.emit(terminal).and_then(|()| sink.emit(evicted)).map_err(|_| "row_damaged")?;
        let events = std::mem::take(&mut *built.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
        let outbox = SurrealSwarmOutboxStore::new_exact(self.storage.clone(), earlier);
        for event in events {
            match outbox.persist(&event.event_id.to_string(), json_text(&event)?, OUTBOX_CAPACITY).await {
                // The ended program stored this event itself, with its own trace. The last step compares it.
                Ok(_) | Err(SurrealSwarmOutboxError::IdempotencyConflict) => {}
                Err(_) => return Err("store_error"),
            }
        }
        Ok(())
    }

    /// Step 3, as the acting login.
    async fn complete_receipt(&self, session: &InterruptedSession, mut receipt: PendingReceipt) -> StepResult {
        receipt.body.insert("status".into(), json!("completed"));
        receipt.body.insert("last_error".into(), Value::Null);
        let write = receipt_write(session, &receipt, None)?;
        write_clean_up(&self.storage, vec![write]).await.map_err(write_word)?;
        Ok(PendingReceipt { version: receipt.version + 1, ..receipt })
    }
}

/// The session of a stored lane, or `None` when the lane ended or is that of a person at the screen.
fn open_lane(row: &EarlierRow, scope: SurrealModelLaneScope) -> Result<Option<InterruptedSession>, &'static str> {
    let body: Value = serde_json::from_str(&row.record_json).map_err(|_| "row_damaged")?;
    if matches!(text(&body, "status").as_str(), "completed" | "failed" | "cancelled")
        || text(&body, "kind") == ModelLaneKind::HumanOperator.as_str()
    {
        return Ok(None);
    }
    let (process_uuid, instance_id) = lane_process_reference(&row.record_json)?;
    Ok(Some(InterruptedSession {
        scope,
        process_uuid,
        instance_id,
        lane_id: Some(row.aggregate_id.clone()),
        receipt: None,
    }))
}

/// The receipt of a row, or `None` when it is completed.
fn pending_receipt(row: EarlierRow) -> Result<Option<DurableSessionCleanupReceipt>, &'static str> {
    let names_a_right = row.names_a_right;
    let receipt = cleanup_receipt_from_surreal(&lane_record_row(row)).map_err(|_| "row_damaged")?;
    match (receipt.status.as_str(), names_a_right) {
        ("completed", _) => Ok(None),
        (_, true) => Err("revocation_receipt"),
        _ => Ok(Some(receipt)),
    }
}

fn stored_receipt(row: EarlierRow) -> Result<(PendingReceipt, DurableSessionCleanupReceipt, bool), &'static str> {
    let names_a_right = row.names_a_right;
    let row = lane_record_row(row);
    let receipt = cleanup_receipt_from_surreal(&row).map_err(|_| "row_damaged")?;
    if receipt.status == "completed" {
        return Err("changed");
    }
    let Ok(Value::Object(body)) = serde_json::from_str(&row.record_json) else {
        return Err("row_damaged");
    };
    let pending =
        PendingReceipt { name: row.aggregate_id, run_id: row.run_id, version: row.event_stream_version, body };
    Ok((pending, receipt, names_a_right))
}

fn stored_lane(row: EarlierRow) -> Result<(ModelLaneRecord, Option<String>), &'static str> {
    let row = lane_record_row(row);
    let stored: SurrealStoredModelLane = serde_json::from_str(&row.record_json).map_err(|_| "row_damaged")?;
    let lane = surreal_lane_record(row).map_err(|_| "row_damaged")?;
    Ok((lane, stored.model_stable_anchor))
}

fn json_text(value: &impl Serialize) -> Result<String, &'static str> {
    serde_json::to_string(value).map_err(|_| "row_damaged")
}

fn write_word(error: CleanUpWriteError) -> &'static str {
    match error {
        CleanUpWriteError::Changed => "changed",
        CleanUpWriteError::Refused => "refused",
        CleanUpWriteError::Storage(error) => {
            tracing::warn!(target: LOG, %error, "a write of the clean-up failed");
            "store_error"
        }
    }
}

/// The next state of the receipt. Its event holds the same text as its row.
fn receipt_write(
    session: &InterruptedSession,
    receipt: &PendingReceipt,
    cleanup_lane: Option<String>,
) -> Result<CleanUpWrite, &'static str> {
    let body = Value::Object(receipt.body.clone());
    let record_json = json_text(&body)?;
    Ok(CleanUpWrite {
        record_id: record_key(SurrealRecordKind::SessionCleanupReceipt, &receipt.name, &session.scope),
        event_id: format!("evt-model-lane-{}", Uuid::now_v7()),
        record_kind: SurrealRecordKind::SessionCleanupReceipt.as_str().to_owned(),
        aggregate_id: receipt.name.clone(),
        run_id: receipt.run_id.clone(),
        event_ledger_stream_id: None,
        expected_event_stream_version: receipt.version,
        event_payload_json: record_json.clone(),
        event_payload_hash: hex::encode(Sha256::digest(record_json.as_bytes())),
        record_json,
        search_terms: ["instance_id", "process_uuid", "status"]
            .map(|field| format!("{field}={}", text(&body, field)))
            .to_vec(),
        cleanup_lane,
        owner_account_id: session.scope.owner_account_id.clone(),
        actor_principal_id: session.scope.actor_principal_id.clone(),
        authenticated_session_id: session.scope.authenticated_session_id.clone(),
        access_space_id: session.scope.access_space_id.clone(),
        workspace_id: session.scope.workspace_id.clone(),
    })
}
