//! What a person and a model read about a proposal.

use crate::proposal::{Accepted, Committed, Decision, DraftError, Refusal, Reviewed, Stage, Waiting};
use crate::{Resolved, Scope};

/// `plain` has no ids. `value` is the same status for a model: `name=value` parts, separated by `;`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub plain: String,
    pub details: String,
    pub value: String,
    /// It is about a decision, so its details stay reachable when the proposal itself is gone.
    pub about_review: bool,
}

fn status(plain: &str, details: impl Into<String>, value: String) -> Status {
    Status { plain: plain.to_owned(), details: details.into(), value, about_review: false }
}

fn review(plain: &str, details: impl Into<String>, value: String) -> Status {
    Status { about_review: true, ..status(plain, details, value) }
}

fn notice(text: impl Into<String>, value: String) -> Status {
    let text = text.into();
    Status { plain: text.clone(), details: text, value, about_review: false }
}

pub(crate) fn queue_busy(operation: &str) -> Status {
    review(
        "This text waits for your decision.",
        "The canonical FEMS review queue is loading, requires retry, or already has a durable proposal awaiting review. \
         Resolve that queue before opening another proposal.",
        format!("state=review_pending;outcome=reentry_blocked;operation_id={operation}"),
    )
}

pub(crate) fn workspace_changed(asked: &Scope, now: Option<&Scope>) -> Status {
    notice(
        "Propose to Memory request expired after the workspace changed. Nothing was submitted.",
        format!(
            "state=blocked;outcome=workspace_changed;request_workspace={};active_workspace={};generation={}",
            asked.workspace, now.map_or("", |scope| &scope.workspace), asked.generation
        ),
    )
}

pub(crate) fn no_draft(error: &DraftError, generation: u64) -> Status {
    let outcome = match error {
        DraftError::NoSelection => "no_selection",
        DraftError::NoDocument { .. } => "missing_document_identity",
        _ => "proposal_open_failed",
    };
    let text = match error {
        DraftError::NoSelection => "Select text or a block first, then run Propose to Memory.".to_owned(),
        other => format!("Cannot propose to memory: {other}"),
    };
    notice(text, format!("state=blocked;outcome={outcome};generation={generation}"))
}

pub(crate) fn expired(operation: &str) -> Status {
    notice(
        "Proposal expired because the active editor or document changed. Nothing was submitted.",
        format!("state=blocked;outcome=selection_context_changed;operation_id={operation};proposal_id=none;event_id=none"),
    )
}

pub(crate) fn cancelled(operation: &str) -> Status {
    notice(
        "Proposal cancelled before submission. Nothing was written or queued.",
        format!(
            "state=cancelled;outcome=cancelled_before_submit;operation_id={operation};proposal_id=none;event_id=none"
        ),
    )
}

pub(crate) fn sending(operation: &str) -> Status {
    status(
        "Your text is being sent for review.",
        "Submitting review-gated proposal… memory is not committed directly.",
        format!("state=submitting;outcome=pending;operation_id={operation}"),
    )
}

/// The same text may have been proposed before. Then the backend answers with that proposal, however far it is.
pub(crate) fn sent(operation: &str, accepted: &Accepted) -> Status {
    let (id, event) = (&accepted.proposal_id, &accepted.flight_recorder_event_id);
    match accepted.status {
        Stage::PendingReview => status(
            "Your text was sent for review. Nothing is stored in memory yet.",
            format!(
                "Proposal {id} accepted for review; correlated FR event {event} persisted. Memory was not committed directly."
            ),
            format!("state=completed;outcome=event_persisted;operation_id={operation};proposal_id={id};event_id={event}"),
        ),
        Stage::Approved => status(
            "This text was approved, but it is not stored yet.",
            format!(
                "Proposal {id} was replayed in durable approved state. Only the explicit commit action is available; \
                 rejection is disabled."
            ),
            format!("state=commit_pending;outcome=approved_replay;operation_id={operation};proposal_id={id}"),
        ),
        stage @ (Stage::Rejected | Stage::Committed) => status(
            match stage {
                Stage::Committed => "This text is already stored in memory.",
                _ => "This text was rejected before. Nothing was stored in memory.",
            },
            format!(
                "Proposal {id} was replayed in terminal {} state. No review or commit controls were mounted.",
                stage.wire()
            ),
            format!("state=terminal;outcome={}_replay;operation_id={operation};proposal_id={id}", stage.wire()),
        ),
    }
}

pub(crate) fn not_sent(operation: &str, error: &Refusal) -> Status {
    status(
        "It is not confirmed that your text was sent for review. Look under Details.",
        format!("Proposal failed: {error}"),
        format!("state=failed;outcome=proposal_failed;operation_id={operation};proposal_id=none;event_id=none"),
    )
}

pub(crate) fn recovered(waiting: &Waiting, generation: u64, count: usize) -> Status {
    let (id, stage) = (&waiting.proposal_id, waiting.stage);
    let (state, plain) = match stage {
        Stage::Approved => ("commit_pending", "This text was approved, but it is not stored yet."),
        _ => ("review_pending", "This text waits for your decision."),
    };
    Status {
        about_review: stage != Stage::Approved,
        ..status(
            plain,
            format!(
                "Recovered {} proposal {id} from the canonical workspace action queue (created {}).",
                stage.wire(), waiting.created_at
            ),
            format!("state={state};outcome=recovered;proposal_id={id};generation={generation};actionable_count={count}"),
        )
    }
}

pub(crate) fn not_listed(error: &Refusal, generation: u64) -> Status {
    review(
        "The proposals that wait for you could not be loaded.",
        format!("Pending FEMS proposal review refresh failed: {error}."),
        format!("state=review_refresh_failed;outcome=backend_error;generation={generation}"),
    )
}

fn choice(decision: Option<Decision>) -> &'static str {
    decision.map_or("commit_approved", Decision::wire)
}

pub(crate) fn deciding(operation: &str, id: &str, decision: Option<Decision>) -> Status {
    let choice = choice(decision);
    review(
        "Your decision is being sent.",
        format!("Recording native operator {choice} decision for proposal {id}…"),
        format!("state=reviewing;outcome={choice};operation_id={operation};proposal_id={id}"),
    )
}

pub(crate) fn decided(operation: &str, resolved: &Resolved) -> Status {
    match resolved {
        Resolved::Stored(Committed {
            proposal_id, commit_id, memory_id, memory_pack_id, memory_pack_hash, commit_report_hash, event_ledger_event_id,
            flight_recorder_event_id, committed_at, ..
        }) => status(
            "The text is now stored in memory.",
            format!(
                "Proposal {proposal_id} was approved and explicitly committed as memory {memory_id}. Commit report \
                 {commit_id}, EventLedger receipt {event_ledger_event_id}, Flight Recorder FR-EVT-MEM-003 \
                 {flight_recorder_event_id}, and strict MemoryPack {memory_pack_id} are durable."
            ),
            format!(
                "state=committed;outcome=approved;operation_id={operation};proposal_id={proposal_id};\
                 memory_id={memory_id};commit_id={commit_id};memory_pack_id={memory_pack_id};\
                 memory_pack_hash={memory_pack_hash};commit_report_hash={commit_report_hash};\
                 event_ledger_event_id={event_ledger_event_id};flight_recorder_event_id={flight_recorder_event_id};\
                 committed_at={committed_at}"
            ),
        ),
        Resolved::Rejected(Reviewed {
            proposal_id, actor_id, correlation_id, event_ledger_event_id, flight_recorder_event_id, reviewed_at, ..
        }) => review(
            "The text was rejected. Nothing was stored in memory.",
            format!(
                "Proposal {proposal_id} was rejected by the native operator review control. Review receipt \
                 {event_ledger_event_id} and Flight Recorder event {flight_recorder_event_id} are durable; no memory item \
                 was committed."
            ),
            format!(
                "state=reviewed;outcome=rejected;terminal=true;operation_id={operation};proposal_id={proposal_id};\
                 actor_id={actor_id};correlation_id={correlation_id};event_ledger_event_id={event_ledger_event_id};\
                 flight_recorder_event_id={flight_recorder_event_id};reviewed_at={reviewed_at}"
            ),
        ),
    }
}

pub(crate) fn not_decided(operation: &str, id: &str, decision: Option<Decision>, error: &Refusal) -> Status {
    let (plain, next) = match error.is_final() {
        true => (
            "This proposal cannot be decided here any more. Handshake loads the open proposals again.",
            "This control was retired because the canonical target is gone, conflicted, or its receipt identity is \
             uncertain; refresh the workspace proposal list before acting again.",
        ),
        false => (
            "Your decision was not confirmed. You can choose again.",
            "The proposal remains available for an explicit retry.",
        ),
    };
    review(
        plain,
        format!("Proposal {id} review failed: {error}. {next}"),
        format!(
            "state=review_failed;outcome={};terminal={};operation_id={operation};proposal_id={id}",
            choice(decision), error.is_final()
        ),
    )
}
