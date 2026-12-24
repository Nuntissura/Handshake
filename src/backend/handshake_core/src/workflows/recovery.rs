//! MT-208: what a micro-task provider attempt did, as canonical authority.
//!
//! Every attempt of `micro_task_executor_v1` has one workflow node execution whose id follows from the
//! job, the micro task, the escalation level, the iteration and a generation. It is created before the
//! provider is called, then gets the provider result and then the validation result. The files under the
//! job directory are projections of it and never decide whether a step ran or completed.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    session_of_the_request, sha256_hex_str, MtPromptEnvelopeHashes, ValidationResult, WorkflowError,
};
use crate::diagnostics::{
    DiagnosticInput, DiagnosticSeverity, DiagnosticSource, DiagnosticSurface, LinkConfidence,
};
use crate::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use crate::llm::{CompletionResponse, TokenUsage};
use crate::models::AiJob;
use crate::storage::surreal::{current_record_user_scope, event_ledger, workflow_store};
use crate::storage::{JobState, NewNodeExecution, WorkflowNodeExecution};
use crate::AppState;

pub(super) const ATTEMPT_SCHEMA_ID: &str = "hsk.workflow_step_attempt@1";
const RESULT_SCHEMA_ID: &str = "hsk.workflow_step_result@1";
const RECOVERY_SCHEMA_ID: &str = "hsk.workflow_step_recovery@1";
const RECEIPT_SCHEMA_ID: &str = "hsk.workflow_step_receipt@1";
const ATTEMPT_NODE_TYPE: &str = "micro_task_step_attempt";
const RECEIPT_AGGREGATE: &str = "workflow_step_attempt";
const PRODUCER: &str = "micro_task_executor";

pub(crate) const ATTEMPT_NOT_UNCONFIRMED: &str = "HSK-409-WORKFLOW-ATTEMPT-NOT-UNCONFIRMED";
pub(super) const UNCONFIRMED: &str = "unconfirmed_side_effect";
pub(super) const CONTEXT_MISMATCH: &str = "recovery_context_mismatch";
pub(super) const RETRY_ACTION: &str = "retry_unconfirmed_attempt";
/// Why a job waits after a failure that came after the model had answered.
pub(super) const ANSWER_KEPT: &str = "recorded_answer_kept";
/// The model answered and the answer could not be written to the attempt.
pub(super) const ANSWER_NOT_STORED: &str = "HSK-500-WORKFLOW-ANSWER-NOT-STORED";

pub(super) fn answer_not_stored(error: WorkflowError) -> WorkflowError {
    WorkflowError::Terminal(format!("{ANSWER_NOT_STORED}: {error}"))
}

/// Who the attempt was made for. A later login of the same account is the same owner.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct AttemptOwner {
    pub account_id: Option<String>,
    pub principal_id: Option<String>,
    pub access_space_id: Option<String>,
    pub workspace_id: Option<String>,
}

/// The owner of the running request, with the login and grant it runs under.
#[derive(Clone, Debug, Default)]
pub(super) struct RequestContext {
    pub owner: AttemptOwner,
    pub authenticated_session_id: Option<String>,
    pub grant_id: Option<String>,
    /// The principal of the live login. The EventLedger takes no other actor from it.
    pub actor: Option<KernelActor>,
}

/// The attempt as it was claimed. Never rewritten.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct AttemptLineage {
    pub schema_id: String,
    pub job_id: Uuid,
    pub workflow_run_id: Uuid,
    pub mt_id: String,
    pub step_id: String,
    pub escalation_level: u32,
    pub iteration: u32,
    pub generation: u32,
    pub idempotency_key: String,
    pub prompt_envelope_hashes: MtPromptEnvelopeHashes,
    pub context_snapshot_id: Uuid,
    pub context_snapshot_hash: String,
    pub model_id: String,
    pub lora_id: Option<String>,
    pub owner: AttemptOwner,
    pub authenticated_session_id: Option<String>,
    pub grant_id: Option<String>,
    pub claim_nonce: Uuid,
}

impl AttemptLineage {
    pub(super) fn attempt_id(&self) -> Uuid {
        attempt_id(
            self.job_id,
            &self.mt_id,
            self.escalation_level,
            self.iteration,
            self.generation,
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ProviderResult {
    pub response_text: String,
    pub response_sha256: String,
    pub tokens_prompt: u32,
    pub tokens_completion: u32,
    pub tokens_total: u32,
    pub latency_ms: u64,
    pub completed_at: DateTime<Utc>,
}

impl ProviderResult {
    pub(super) fn of(response: &CompletionResponse) -> Self {
        Self {
            response_text: response.text.clone(),
            response_sha256: sha256_hex_str(&response.text),
            tokens_prompt: response.usage.prompt_tokens,
            tokens_completion: response.usage.completion_tokens,
            tokens_total: response.usage.total_tokens,
            latency_ms: response.latency_ms,
            completed_at: Utc::now(),
        }
    }

    pub(super) fn response(&self) -> CompletionResponse {
        CompletionResponse {
            text: self.response_text.clone(),
            usage: TokenUsage {
                prompt_tokens: self.tokens_prompt,
                completion_tokens: self.tokens_completion,
                total_tokens: self.tokens_total,
            },
            latency_ms: self.latency_ms,
        }
    }

    fn intact(&self) -> bool {
        sha256_hex_str(&self.response_text) == self.response_sha256
    }
}

/// A person's permission to repeat what an unconfirmed attempt may have done already.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct RetryDecision {
    pub account_id: Option<String>,
    pub authenticated_session_id: Option<String>,
    pub decided_at: DateTime<Utc>,
}

/// What the attempt is known to have done. A `completed` record has every result that the step needs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct AttemptResult {
    pub schema_id: String,
    #[serde(default)]
    pub provider: Option<ProviderResult>,
    #[serde(default)]
    pub validation: Option<ValidationResult>,
    #[serde(default)]
    pub retry_decision: Option<RetryDecision>,
}

impl Default for AttemptResult {
    fn default() -> Self {
        Self {
            schema_id: RESULT_SCHEMA_ID.to_string(),
            provider: None,
            validation: None,
            retry_decision: None,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Attempt {
    pub id: Uuid,
    pub status: JobState,
    pub lineage: AttemptLineage,
    pub result: AttemptResult,
    pub started_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub(super) enum StepState {
    /// No canonical record: the provider was never asked.
    NeverStarted { generation: u32 },
    /// Every result that the step needs is recorded on the attempt.
    Confirmed(Box<Attempt>),
    /// The answer is recorded and a person allowed the validation to run again.
    ValidationRerun(Box<Attempt>),
    /// Something may have happened and nothing proves how it ended.
    Unconfirmed(Box<Attempt>),
    /// A person allowed a new attempt in its place.
    Superseded,
    /// The attempt belongs to another account, principal, access space or workspace.
    ForeignOwner(Box<Attempt>),
}

/// The typed recovery state of one step, for the job outputs and the views that read them.
#[derive(Clone, Debug, Serialize)]
pub(super) struct StepRecovery {
    pub schema_id: &'static str,
    pub status: &'static str,
    pub reason: &'static str,
    pub attempt_id: Uuid,
    pub mt_id: String,
    pub escalation_level: u32,
    pub iteration: u32,
    pub provider_result_recorded: bool,
    pub workflow_run_id: Option<Uuid>,
    pub idempotency_key: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub allowed_actions: Vec<&'static str>,
}

impl StepRecovery {
    /// `None` when the step can go on by itself.
    pub(super) fn of(state: &StepState) -> Option<Self> {
        let (attempt, foreign) = match state {
            StepState::Unconfirmed(attempt) => (attempt, false),
            StepState::ForeignOwner(attempt) => (attempt, true),
            _ => return None,
        };
        let mut recovery = Self {
            schema_id: RECOVERY_SCHEMA_ID,
            status: UNCONFIRMED,
            reason: "the model was asked and no answer is recorded",
            attempt_id: attempt.id,
            mt_id: attempt.lineage.mt_id.clone(),
            escalation_level: attempt.lineage.escalation_level,
            iteration: attempt.lineage.iteration,
            provider_result_recorded: false,
            workflow_run_id: None,
            idempotency_key: None,
            started_at: None,
            allowed_actions: Vec::new(),
        };
        if foreign {
            // Nothing of the attempt itself is shown to another owner.
            recovery.status = CONTEXT_MISMATCH;
            recovery.reason = "the step was started under another account or access";
            return Some(recovery);
        }
        recovery.provider_result_recorded = attempt.result.provider.is_some();
        if recovery.provider_result_recorded {
            recovery.reason = "the answer of the model is recorded and its validation is not";
        }
        recovery.workflow_run_id = Some(attempt.lineage.workflow_run_id);
        recovery.idempotency_key = Some(attempt.lineage.idempotency_key.clone());
        recovery.started_at = Some(attempt.started_at);
        if matches!(attempt.status, JobState::Running) {
            recovery.allowed_actions.push(RETRY_ACTION);
        }
        Some(recovery)
    }

    /// The recovery state as it goes into the job outputs.
    pub(super) fn projection(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

pub(super) fn attempt_id(
    job_id: Uuid,
    mt_id: &str,
    escalation_level: u32,
    iteration: u32,
    generation: u32,
) -> Uuid {
    let digest = Sha256::digest(
        format!("{ATTEMPT_SCHEMA_ID}\n{job_id}\n{mt_id}\n{escalation_level}\n{iteration}\n{generation}")
            .as_bytes(),
    );
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    Uuid::from_bytes(bytes)
}

pub(super) async fn request_context(state: &AppState) -> Result<RequestContext, WorkflowError> {
    let Some(scope) = current_record_user_scope() else {
        return Ok(RequestContext::default());
    };
    let session = session_of_the_request(state, &scope).await?;
    Ok(RequestContext {
        owner: AttemptOwner {
            account_id: Some(session.identity.account_id),
            principal_id: Some(session.identity.principal_id),
            access_space_id: Some(session.identity.access_space_id),
            workspace_id: scope.workspace_id,
        },
        authenticated_session_id: Some(scope.session_id),
        grant_id: scope.grant_id,
        actor: Some(event_ledger::actor_from_parts(
            &session.actor_kind,
            session.actor_id,
        )?),
    })
}

/// A record the caller may not read looks like no record. The node of the current run proves that the
/// caller reads the records of this job, so that "no attempt" means that there is none.
async fn ensure_records_readable(
    state: &AppState,
    job_id: Uuid,
    workflow_run_id: Uuid,
) -> Result<(), WorkflowError> {
    if current_record_user_scope().is_none() {
        return Ok(());
    }
    let job_node = job_id.to_string();
    let nodes = state
        .storage
        .list_workflow_node_executions(workflow_run_id)
        .await?;
    if nodes.iter().any(|node| node.node_id == job_node) {
        Ok(())
    } else {
        Err(WorkflowError::Terminal(
            "HSK-403-WORKFLOW-RECOVERY-READ-DENIED".into(),
        ))
    }
}

fn parse_attempt(row: WorkflowNodeExecution) -> Result<Attempt, WorkflowError> {
    let unreadable = || {
        WorkflowError::Terminal(format!("HSK-500-WORKFLOW-ATTEMPT-UNREADABLE: {}", row.id))
    };
    let lineage = row
        .input_payload
        .clone()
        .and_then(|value| serde_json::from_value::<AttemptLineage>(value).ok())
        .filter(|lineage| lineage.schema_id == ATTEMPT_SCHEMA_ID)
        .ok_or_else(unreadable)?;
    let result = match row.output_payload.clone() {
        Some(value) => serde_json::from_value::<AttemptResult>(value).map_err(|_| unreadable())?,
        None => AttemptResult::default(),
    };
    Ok(Attempt {
        id: row.id,
        status: row.status,
        lineage,
        result,
        started_at: row.started_at,
    })
}

async fn load(state: &AppState, id: Uuid) -> Result<Option<Attempt>, WorkflowError> {
    workflow_store::get_node_execution(&state.surreal, id)
        .await?
        .map(parse_attempt)
        .transpose()
}

fn classify(attempt: Attempt, owner: &AttemptOwner) -> StepState {
    if attempt.lineage.owner != *owner {
        return StepState::ForeignOwner(Box::new(attempt));
    }
    if matches!(attempt.status, JobState::Cancelled) {
        return StepState::Superseded;
    }
    let answered = attempt
        .result
        .provider
        .as_ref()
        .is_some_and(ProviderResult::intact);
    match attempt.status {
        JobState::Completed if answered => StepState::Confirmed(Box::new(attempt)),
        JobState::Running if answered && attempt.result.retry_decision.is_some() => {
            StepState::ValidationRerun(Box::new(attempt))
        }
        _ => StepState::Unconfirmed(Box::new(attempt)),
    }
}

/// The newest attempt of one step that no retry replaced.
pub(super) async fn find(
    state: &AppState,
    job_id: Uuid,
    workflow_run_id: Uuid,
    mt_id: &str,
    escalation_level: u32,
    iteration: u32,
) -> Result<StepState, WorkflowError> {
    ensure_records_readable(state, job_id, workflow_run_id).await?;
    let context = request_context(state).await?;
    let mut generation = 0;
    loop {
        let id = attempt_id(job_id, mt_id, escalation_level, iteration, generation);
        let Some(attempt) = load(state, id).await? else {
            return Ok(StepState::NeverStarted { generation });
        };
        match classify(attempt, &context.owner) {
            StepState::Superseded => generation += 1,
            found => return Ok(found),
        }
    }
}

/// The attempt that a ledger step names.
pub(super) async fn inspect(
    state: &AppState,
    job_id: Uuid,
    workflow_run_id: Uuid,
    id: Uuid,
) -> Result<StepState, WorkflowError> {
    ensure_records_readable(state, job_id, workflow_run_id).await?;
    let context = request_context(state).await?;
    Ok(match load(state, id).await? {
        Some(attempt) if attempt.lineage.job_id == job_id => classify(attempt, &context.owner),
        Some(attempt) => StepState::ForeignOwner(Box::new(attempt)),
        None => StepState::NeverStarted { generation: 0 },
    })
}

/// Records the attempt before the provider is asked. A second claim of the same step fails.
pub(super) async fn claim(
    state: &AppState,
    lineage: &AttemptLineage,
) -> Result<Uuid, WorkflowError> {
    let id = lineage.attempt_id();
    let node = NewNodeExecution {
        workflow_run_id: lineage.workflow_run_id,
        node_id: lineage.step_id.clone(),
        node_type: ATTEMPT_NODE_TYPE.to_string(),
        status: JobState::Running,
        // The node of the job itself is number 1.
        sequence: 2,
        input_payload: Some(
            serde_json::to_value(lineage)
                .map_err(|error| WorkflowError::Terminal(error.to_string()))?,
        ),
        started_at: Utc::now(),
    };
    if let Err(error) =
        workflow_store::create_node_execution_with_id(&state.surreal, id, node).await
    {
        // Only the acknowledgement may be lost, so the record is read again before anything else.
        match load(state, id).await? {
            Some(attempt) if attempt.lineage.claim_nonce == lineage.claim_nonce => {}
            Some(_) => {
                return Err(WorkflowError::Terminal(
                    "HSK-409-WORKFLOW-ATTEMPT-CLAIMED".into(),
                ))
            }
            None => return Err(error.into()),
        }
    }
    Ok(id)
}

/// Writes what the attempt did while it still runs. A superseded or finished attempt takes nothing more.
pub(super) async fn record(
    state: &AppState,
    id: Uuid,
    result: &AttemptResult,
    status: JobState,
) -> Result<(), WorkflowError> {
    let output = serde_json::to_value(result)
        .map_err(|error| WorkflowError::Terminal(error.to_string()))?;
    let written = workflow_store::settle_node_execution(
        &state.surreal,
        id,
        JobState::Running,
        status.clone(),
        output.clone(),
    )
    .await;
    if matches!(written, Ok(Some(_))) {
        return Ok(());
    }
    // The write may have happened although its acknowledgement did not arrive.
    if let Some(attempt) = load(state, id).await? {
        if attempt.status == status && serde_json::to_value(&attempt.result).ok() == Some(output) {
            return Ok(());
        }
    }
    match written {
        Err(error) => Err(error.into()),
        Ok(_) => Err(WorkflowError::Terminal(
            "HSK-409-WORKFLOW-ATTEMPT-SUPERSEDED".into(),
        )),
    }
}

/// The EventLedger receipt of one stage of an attempt. The key makes a repeat return the first receipt.
pub(super) async fn receipt(
    state: &AppState,
    lineage: &AttemptLineage,
    event_type: KernelEventType,
    stage: &str,
) -> Result<(), WorkflowError> {
    let id = lineage.attempt_id();
    let actor = request_context(state)
        .await?
        .actor
        .unwrap_or_else(|| KernelActor::System(PRODUCER.to_string()));
    let event = NewKernelEvent::builder(
        format!("workflow-job:{}", lineage.job_id),
        format!("workflow-run:{}", lineage.workflow_run_id),
        event_type,
        actor,
    )
    .aggregate(RECEIPT_AGGREGATE, id.to_string())
    .idempotency_key(format!("workflow-step:{id}:{stage}"))
    .source_component(PRODUCER)
    .payload(json!({
        "schema_id": RECEIPT_SCHEMA_ID,
        "workspace_id": lineage.owner.workspace_id,
        "job_id": lineage.job_id,
        "workflow_run_id": lineage.workflow_run_id,
        "attempt_id": id,
        "mt_id": lineage.mt_id,
        "stage": stage,
    }))
    .build()
    .map_err(|error| WorkflowError::Terminal(error.to_string()))?;
    state.storage.append_kernel_event(event).await?;
    Ok(())
}

/// Whether a run of this job has an answer of the model on record. A job that has one is not ended by a
/// failure: it can be resumed, and the answer is used without asking the model again.
pub(super) async fn job_keeps_an_answer(state: &AppState, job_id: Uuid) -> bool {
    match workflow_store::job_has_recorded_answer(&state.surreal, job_id, ATTEMPT_NODE_TYPE).await {
        Ok(kept) => kept,
        Err(error) => {
            tracing::error!(target: "handshake_core::recovery", %job_id, %error,
                "the recorded attempts of a failed job could not be read");
            false
        }
    }
}

/// The internal diagnostics record of a recovery event: a fixed code and typed values, never a prompt, an
/// answer, a path or the text of an error. A record that cannot be written does not change the job.
pub(super) async fn diagnose(
    state: &AppState,
    job_id: Uuid,
    severity: DiagnosticSeverity,
    code: &str,
    message: String,
) {
    let input = DiagnosticInput {
        title: format!("Micro task recovery: {code}"),
        message,
        severity,
        source: DiagnosticSource::Engine,
        surface: DiagnosticSurface::System,
        tool: Some(PRODUCER.to_string()),
        code: Some(code.to_string()),
        tags: None,
        wsid: current_record_user_scope().and_then(|scope| scope.workspace_id),
        job_id: Some(job_id.to_string()),
        model_id: None,
        actor: None,
        capability_id: None,
        policy_decision_id: None,
        locations: None,
        evidence_refs: None,
        link_confidence: LinkConfidence::Direct,
        status: None,
        count: None,
        first_seen: None,
        last_seen: None,
        timestamp: None,
        updated_at: None,
    };
    let recorded = match input.into_diagnostic() {
        Ok(diagnostic) => state
            .diagnostics
            .record_diagnostic(diagnostic)
            .await
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = recorded {
        tracing::error!(target: "handshake_core::recovery", %job_id, code, %error,
            "a recovery diagnostic was not recorded");
    }
}

/// The governed reconciliation of an unconfirmed attempt: the signed-in person accepts that what the
/// attempt may have done is done again. A recorded answer is kept, so then only the validation runs again.
pub(crate) async fn allow_unconfirmed_retry(
    state: &AppState,
    job: &AiJob,
    id: Uuid,
) -> Result<(), WorkflowError> {
    let refused = || WorkflowError::Terminal(ATTEMPT_NOT_UNCONFIRMED.to_string());
    let context = request_context(state).await?;
    let attempt = load(state, id).await?.ok_or_else(refused)?;
    if attempt.lineage.job_id != job.job_id
        || attempt.lineage.owner != context.owner
        || !matches!(attempt.status, JobState::Running)
    {
        diagnose(
            state,
            job.job_id,
            DiagnosticSeverity::Warning,
            "HSK-MT-RETRY-REFUSED",
            format!("attempt {id}"),
        )
        .await;
        return Err(refused());
    }
    let answered = attempt
        .result
        .provider
        .as_ref()
        .is_some_and(ProviderResult::intact);
    let status = if answered {
        JobState::Running
    } else {
        JobState::Cancelled
    };
    let mut result = attempt.result.clone();
    result.retry_decision = Some(RetryDecision {
        account_id: context.owner.account_id,
        authenticated_session_id: context.authenticated_session_id,
        decided_at: Utc::now(),
    });
    record(state, id, &result, status).await?;
    receipt(
        state,
        &attempt.lineage,
        KernelEventType::SessionRetryScheduled,
        "retry_allowed",
    )
    .await
}
