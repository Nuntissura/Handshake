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

#[cfg(all(test, feature = "test-utils", feature = "surreal-test-support"))]
pub(crate) mod tests {
    //! The lanes, receipts and process rows are written by the product's own writers. Only the process itself is not
    //! real: its rows are built here, and the program that owned it is a socket that the test closes.
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrder};
    use std::time::Duration;

    use super::super::ended_lane_write_tests::Case;
    use super::super::revocation_purpose_tests::table_rows;
    use super::*;
    use crate::model_runtime::ModelId;
    use crate::process_ledger::{
        EmbeddedRuntimeInstanceDescriptor, LedgerEvent, ProcessEngineKind, ProcessLedgerStore, ProcessRuntimeOwner,
        ProcessStart, ProcessStop, StaleSessionSource, SurrealModelLaneStaleSessionSource,
        EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID, EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL,
    };
    use crate::storage::surreal::bootstrap_production_schemas;
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    use crate::test_harness::crdt_workspace::{AuthenticatedModelLaneFixture, AuthenticatedModelLaneTestOperation};

    const NAVIGATE: &str = "model_lane.navigation.read";

    /// A signed-in person whose right ends after `steps` steps.
    struct Login {
        operation: AuthenticatedModelLaneTestOperation,
        steps: AtomicUsize,
    }

    impl Login {
        async fn creates(fixture: &AuthenticatedModelLaneFixture, steps: usize) -> Self {
            let operation = fixture.workspace_create().await.expect("the right to create");
            Self { operation, steps: AtomicUsize::new(steps) }
        }
    }

    impl LoginAuthority for Login {
        fn run<'a>(&'a self, step: BoxFuture<'a, StepResult>) -> BoxFuture<'a, Option<StepResult>> {
            Box::pin(async move {
                let left = |left: usize| left.checked_sub(1);
                self.steps.fetch_update(AtomicOrder::SeqCst, AtomicOrder::SeqCst, left).ok()?;
                self.operation.run(async { Ok(step.await) }).await.ok()
            })
        }
    }

    pub(crate) struct Interrupted {
        case: Case,
        processes: SurrealProcessLedgerStore,
        /// The lease of the program that ran the lanes. It is dead when this is closed.
        lease: Option<std::net::UdpSocket>,
        owner: ProcessRuntimeOwner,
    }

    impl Interrupted {
        async fn open(label: &str) -> Self {
            Self::open_on_channel(label, None).await
        }

        /// `channel` is the hash of a live native channel, for a test that signs in with request headers.
        pub(crate) async fn open_on_channel(label: &str, channel: Option<&str>) -> Self {
            let case = Case::open_with(label, &[NAVIGATE], channel).await;
            bootstrap_production_schemas(case.isolated.storage()).await.expect("production schemas");
            let lease = std::net::UdpSocket::bind(("127.0.0.1", 0)).expect("bind a lease");
            let owner = ProcessRuntimeOwner {
                runtime_instance_id: Uuid::now_v7(),
                host_scope_id: "this-host".to_owned(),
                lease_schema_id: EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID.to_owned(),
                lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned(),
                lease_address: "127.0.0.1".to_owned(),
                lease_port: lease.local_addr().expect("the address of a lease").port(),
            };
            let processes = SurrealProcessLedgerStore::new(case.isolated.storage().clone());
            Self { case, processes, lease: Some(lease), owner }
        }

        /// The START of a process of `instance`.
        fn start_of(&self, process: Uuid, instance: &str) -> ProcessStart {
            let exact = &self.case.fixture.identity.exact;
            ProcessStart::new(ProcessEngineKind::LlamaCpp, "clean-up-test", Some("WP-KERNEL-012".into()))
                .with_process_uuid(process)
                .with_runtime_owner(self.owner.clone())
                .with_metadata_jsonb(json!({
                    "instance_id": instance,
                    "owner_account_id": exact.owner_account_id.to_string(),
                    "actor_principal_id": exact.actor_principal_id.to_string(),
                    "authenticated_session_id": exact.authenticated_session_id.to_string(),
                    "access_space_id": exact.access_space_id.to_string(),
                    "workspace_id": exact.workspace_id.as_str(),
                }))
        }

        /// Stores the START of a process of `instance`.
        async fn start(&self, process: Uuid, instance: &str) -> ProcessStart {
            let start = self.start_of(process, instance);
            self.processes.write_batch(vec![LedgerEvent::Start(start.clone())]).await.expect("store the START");
            start
        }

        async fn stop(&self, start: &ProcessStart) {
            let stop = ProcessStop::from_start(start, None).with_stop_reason("kill:kill");
            self.processes.write_batch(vec![LedgerEvent::Stop(stop)]).await.expect("store the STOP");
        }

        pub(crate) fn storage(&self) -> &SurrealStorage {
            self.case.isolated.storage()
        }

        /// The login that started the lanes.
        pub(crate) fn fixture(&self) -> &AuthenticatedModelLaneFixture {
            &self.case.fixture
        }

        /// A running lane with a process that ended. `receipt` is the end that its session had recorded.
        pub(crate) async fn lane(&self, lane_id: &str, receipt: Option<&str>) -> ModelLaneRecord {
            self.launched(lane_id, receipt, false).await
        }

        async fn launched(&self, lane_id: &str, receipt: Option<&str>, cloud: bool) -> ModelLaneRecord {
            let process = Uuid::now_v7();
            let instance = format!("{}#1", ModelId::new_v7());
            let session = format!("swarm-session:{instance}");
            let mut lane = self.case.lane(&self.case.posture.lane_id).await.inner;
            lane.lane_id = lane_id.into();
            lane.lane_span_id = format!("span-{lane_id}");
            lane.session_id = session.clone();
            lane.model_session_id = session.clone();
            lane.process_ownership_ref = Some(format!("process-ledger://{process}"));
            let locus = lane.locus_binding.as_mut().expect("lane locus");
            locus.session_id = session.clone();
            locus.model_session_id = session;
            if cloud {
                lane.kind = ModelLaneKind::CloudModel;
                lane.runtime_binding = RuntimeBinding::Cloud;
                lane.launch_authority = LaunchAuthority::CloudLane;
                lane.provider_kind = ModelLaneProviderKind::OpenAi;
                lane.backend = "cloud_lane_openai".into();
                lane.adapter_id = "openai_byok".into();
                lane.model_id = Some("consented-cloud-model".into());
                lane.projection_plan_ref = Some(format!("projection-plan://{lane_id}"));
                lane.consent_receipt_ref = Some(format!("cloud-consent-receipt://{lane_id}"));
                lane.last_runtime_status_ref = lane.process_ownership_ref.clone();
                self.fixture().record_consent_for(&lane).await.expect("store the consent");
            }
            let registry = self.fixture().capabilities.clone();
            let lane = self.case.create
                .run_with_configured_registry(registry, self.case.store.record_lane(lane))
                .await
                .expect("store the lane");
            self.stop(&self.start(process, &instance).await).await;
            if let Some(end) = receipt {
                self.case.store
                    .record_session_cleanup_receipt(&instance, Some(lane_id), process, Uuid::now_v7(), Uuid::now_v7(),
                        "cleanup_pending", end, "the recorded reason", 7, None)
                    .await
                    .expect("store the receipt");
            }
            lane
        }

        pub(crate) async fn see_dead_programs(&mut self) {
            drop(self.lease.take());
            let gap = Duration::from_millis(200);
            let source = SurrealModelLaneStaleSessionSource::new(
                self.case.isolated.storage().clone(),
                EmbeddedRuntimeInstanceDescriptor {
                    instance_id: Uuid::now_v7(),
                    host_scope_id: "this-host".to_owned(),
                    lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_owned(),
                    loopback_address: "127.0.0.1".parse().expect("a loopback address"),
                    loopback_port: 1,
                },
            )
            .with_dead_owner_confirmation_gap(gap);
            source.record_dead_owners().await.expect("the first look");
            tokio::time::sleep(gap).await;
            source.record_dead_owners().await.expect("the second look");
        }

        /// The lanes in the list of earlier runs, by their ids, as `login` gets them.
        async fn listed(&self, login: &AuthenticatedModelLaneFixture) -> Value {
            let right = login
                .operation(ResourceKind::Workspace, &login.identity.workspace_id, ResourceAction::Read, NAVIGATE)
                .await
                .expect("the right to read the list");
            let store = login.store();
            let list = right.run(store.earlier_runs(None, 20)).await.expect("the list of earlier runs");
            list.runs.iter().flat_map(|run| &run.lanes).map(|lane| (lane.lane_id.clone(), json!(lane))).collect()
        }

        async fn find(&self, login: &AuthenticatedModelLaneFixture) -> SessionCleanUp {
            SessionCleanUp::find(self.case.isolated.storage().clone(), login.identity.exact.clone(), Uuid::now_v7())
                .await
                .expect("find the interrupted sessions")
        }

        /// The stored value of a lane or receipt, read as root.
        pub(crate) async fn stored(&self, name: &str) -> Value {
            let rows = table_rows(self.case.isolated.storage(), "model_lane_authority").await;
            let row = rows.iter().find(|row| row.values["aggregate_id"] == json!(name)).unwrap_or_else(|| panic!("{name}"));
            serde_json::from_str(row.values["record_json"].as_str().expect("a stored text")).expect("a stored value")
        }

        pub(crate) async fn close(self) {
            let Self { case, processes, .. } = self;
            drop(processes);
            case.close().await;
        }

        async fn receipt_of(&self, lane: &ModelLaneRecord) -> Value {
            let process = lane.process_ownership_ref.as_deref().expect("a process").replace("process-ledger://", "");
            self.stored(&format!("session-cleanup:{}:{process}", instance(lane))).await
        }
    }

    fn instance(lane: &ModelLaneRecord) -> String {
        lane.model_session_id.replace("swarm-session:", "")
    }

    fn words(clean_up: &SessionCleanUp) -> Vec<&'static str> {
        clean_up.waiting.iter().map(|(_, word)| *word).collect()
    }

    #[tokio::test]
    async fn the_next_login_ends_what_a_dead_program_left_open_and_keeps_every_recorded_end() {
        let mut run = Interrupted::open("clean-up-ends").await;
        let lost = run.lane("lane-lost", None).await;
        let mut recorded = Vec::new();
        for end in ["Completed", "Failed", "Cancelled"] {
            recorded.push((end, run.lane(&format!("lane-{}", end.to_lowercase()), Some(end)).await));
        }
        let ended = run.lane("lane-ended", Some("Completed")).await;
        run.case.create
            .run(run.case.store.record_lane_terminal_status(&ended.lane_id, ModelLaneStatus::Completed, "completed"))
            .await
            .expect("this lane ended before the crash");
        let ended_before = run.stored("lane-ended").await;
        let cloud = run.launched("lane-cloud", None, true).await;

        let first = run.case.fixture.another_login().await.expect("the next login");
        let second = run.case.fixture.another_login().await.expect("one more login");
        assert!(run.find(&run.case.fixture).await.waiting.is_empty(), "a login never cleans up its own lanes");
        let mut early = run.find(&first).await;
        let kept: Vec<_> = early.kept.iter().map(|(_, word)| *word).collect();
        assert_eq!(kept, ["row_damaged"], "the lane of the fixture names no process id");
        assert_eq!(early.pass(&Login::creates(&first, 99).await).await, PassEnd::Waiting);
        assert_eq!(words(&early), ["owner_alive_or_unknown"; 6]);
        assert_eq!(run.stored("lane-lost").await["status"], "ready");

        // A process row that names no program does not end the walk over the programs.
        let mut unowned = run.start_of(Uuid::now_v7(), "another-session");
        unowned.runtime_owner = None;
        run.processes.write_batch(vec![LedgerEvent::Start(unowned)]).await.expect("store a row without an owner");

        // The first login is signed out after the end of one lane. The next one goes on there.
        run.see_dead_programs().await;
        let listed = run.listed(&second).await;
        assert_eq!(listed["lane-lost"]["open_because"], "next_sign_in", "no clean-up works");
        assert_eq!(listed[&run.case.posture.lane_id]["open_because"], "row_damaged");
        run.storage().set_session_clean_up_works(true);
        assert_eq!(run.listed(&second).await["lane-lost"]["open_because"], "waiting");
        assert_eq!(early.pass(&Login::creates(&first, 1).await).await, PassEnd::LoginEnded);
        let half = run.receipt_of(&lost).await;
        assert_eq!((&half["status"], &half["closed_by"]["cause"]), (&json!("cleanup_pending"), &json!("end_not_recorded")));
        let mut clean_up = run.find(&second).await;
        let end = clean_up.pass(&Login::creates(&second, 99).await).await;
        assert_eq!((end, words(&clean_up)), (PassEnd::Done, Vec::new()));
        assert_eq!(clean_up.closed, 6);

        let lane = run.stored("lane-lost").await;
        assert_eq!((&lane["status"], &lane["failstate_code"]), (&json!("failed"), &json!("CX-MM-013")));
        assert_eq!(lane["reason_ref"], "terminal-reason://dexterity/lane-lost/end_not_recorded");
        let listed = run.listed(&second).await;
        let closed = &listed["lane-lost"];
        assert_eq!((&closed["open_because"], &closed["closed"]["cause"]), (&Value::Null, &json!("end_not_recorded")));
        let stored = run.stored("lane-cloud").await;
        assert_eq!((&stored["status"], &stored["failstate_code"]), (&json!("failed"), &json!("CX-MM-013")));
        assert_eq!(run.receipt_of(&cloud).await["status"], "completed");
        for (end, lane) in &recorded {
            let word = end.to_lowercase();
            let stored = run.stored(&lane.lane_id).await;
            let code = if *end == "Completed" { Value::Null } else { json!(&word) };
            assert_eq!((&stored["status"], &stored["failstate_code"]), (&json!(&word), &code));
            let receipt = run.receipt_of(lane).await;
            assert_eq!((&receipt["status"], &receipt["reason"]), (&json!("completed"), &json!("the recorded reason")));
            assert_eq!(receipt["closed_by"]["cause"], "stored_end");
        }
        assert_eq!(run.stored("lane-ended").await, ended_before, "a lane that ended by itself is not touched");
        assert_eq!(run.receipt_of(&ended).await["closed_by"]["cause"], "events_only");
        let receipt = run.receipt_of(&lost).await;
        assert_eq!((&receipt["status"], &receipt["closed_by"]), (&json!("completed"), &half["closed_by"]));
        let events = table_rows(run.case.isolated.storage(), "swarm_terminal_event_outbox").await;
        assert_eq!(events.len(), 12, "two events for each session, under the login that started it");
        let earlier = json!(run.case.fixture.identity.exact.authenticated_session_id.to_string());
        assert!(events.iter().all(|event| event.values["authenticated_session_id"] == earlier));
        assert!(run.find(&second).await.waiting.is_empty(), "nothing is left");
        assert_eq!(run.case.lane("lane-lost").await.status, ModelLaneStatus::Failed, "its own login still reads it");
        drop((early, clean_up, first, second));
        run.close().await;
    }

    /// The first write of a clean-up without the questions that the program asks before it.
    async fn straight(
        clean_up: &SessionCleanUp,
        session: &InterruptedSession,
        lane: &ModelLaneRecord,
        stop: &ProvenStop,
        login: &Login,
    ) -> Result<(), &'static str> {
        let end = CleanupChoice::EndLane { end: LaneEnd::NotRecorded, reason: CRASHED_LANE_REASON };
        let anchor = None;
        let step = with_model_lane_operation(
            ContextCoordinationPurpose::LaneCleanup,
            clean_up.write_end(session, end, Some((lane, &anchor, 1)), None, stop.clone()),
        );
        let written = login.run(Box::pin(step)).await;
        written.expect("the login is live").map(|_| ())
    }

    /// The program asks first and says why. The rules of the database refuse the same without it: `changed` when they do
    /// not even show the lane to the acting login, because a proof is missing, and `refused` when they reject the event.
    #[tokio::test]
    async fn nothing_ends_a_lane_without_proof_or_without_the_right() {
        let mut run = Interrupted::open("clean-up-refused").await;
        let lane = run.lane("lane-open", None).await;
        let before = run.stored("lane-open").await;
        let next = run.case.fixture.another_login().await.expect("the next login");
        let login = Login::creates(&next, 99).await;
        let colleague = run.case.fixture.colleague("other-person").await.expect("another person");
        let reads = Login { operation: next.workspace_read().await.expect("the right to read"), steps: AtomicUsize::new(99) };

        let mut clean_up = run.find(&next).await;
        let session = clean_up.waiting[0].0.clone();
        let scope = ReclaimResourceScope::from_exact(&run.case.fixture.identity.exact).expect("the ids of the login");
        let state = run.processes
            .session_process_state(&scope, session.process_uuid, session.instance_id.clone()).await
            .expect("read the process").expect("the process is stored");
        let stop = ProvenStop {
            stopped_at: state.stopped_at.expect("the process ended"), word: "kill:kill".into(), exit_code: None,
        };
        let other_stop = ProvenStop { stopped_at: stop.stopped_at + chrono::Duration::seconds(1), ..stop.clone() };
        assert_eq!(straight(&clean_up, &session, &lane, &stop, &login).await, Err("changed"), "its program may run");
        run.see_dead_programs().await;
        assert_eq!(straight(&clean_up, &session, &lane, &other_stop, &login).await, Err("refused"), "another STOP");
        assert!(straight(&clean_up, &session, &lane, &stop, &reads).await.is_err(), "a login that may only read");
        assert!(run.find(&colleague).await.waiting.is_empty(), "another person finds nothing");

        let earlier = run.case.fixture.workspace_read().await.expect("the earlier login");
        let mut held = earlier
            .run(run.case.store.hold_context_bundle_fence_for_test(&lane.run_id, Some(&lane.lane_id)))
            .await
            .expect("an operation holds the lane");
        assert_eq!(straight(&clean_up, &session, &lane, &stop, &login).await, Err("changed"), "a held operation");
        earlier.run(async { held.release().await.map_err(ModelLaneError::from) }).await.expect("the operation ends");

        let sibling = run.start(Uuid::now_v7(), &instance(&lane)).await;
        assert_eq!(clean_up.pass(&login).await, PassEnd::Waiting);
        assert_eq!(words(&clean_up), ["open_sibling"]);
        assert_eq!(straight(&clean_up, &session, &lane, &stop, &login).await, Err("changed"), "an open sibling");
        assert_eq!(run.stored("lane-open").await, before);
        let events = table_rows(run.case.isolated.storage(), "swarm_terminal_event_outbox").await;
        assert!(events.is_empty(), "no event says that the session ended");

        run.stop(&sibling).await;
        assert_eq!(straight(&clean_up, &session, &lane, &stop, &login).await, Ok(()), "the same write with every proof");
        drop((clean_up, login, reads, next, colleague, held, earlier));
        run.close().await;
    }
}
