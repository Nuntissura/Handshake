//! Sends proposals to memory, lists the ones that wait, and sends the decisions on them.
//!
//! An answer counts only when it is about the same proposal and names its events.

use std::sync::Arc;
use std::time::Duration;

use handshake_app_state_memory_proposals::proposal::{
    Accepted, Committed, Decision, Proposal, Refusal, Reviewed, Stage, Waiting,
};
use handshake_app_state_memory_proposals::{Answer, Ask, Found, Question, Resolved};
use handshake_app_state_session::AuthenticatedContext;
use handshake_backend_connection::{shared_client, AuthenticatedRequest};
use reqwest::{Method, RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const REVIEWER: &str = "native-editor-fems-reviewer";

pub struct MemoryProposalsBackend {
    address: String,
    account: Option<Arc<AuthenticatedContext>>,
}

/// Who asks, and for which run.
struct Identity<'a> {
    actor: &'a str,
    kind: &'a str,
    run: String,
}

impl MemoryProposalsBackend {
    pub fn new(address: impl Into<String>, account: Option<Arc<AuthenticatedContext>>) -> Self {
        Self { address: address.into(), account }
    }

    pub async fn ask(&self, ask: Ask) -> Answer {
        let workspace = &ask.workspace;
        let found = match ask.question {
            Question::List => Found::List(self.list(workspace).await),
            Question::Send(proposal) => Found::Sent(self.send(&proposal).await),
            Question::Decide { proposal, decision } => Found::Decided(self.decide(workspace, &proposal, decision).await),
            Question::Store { proposal } => Found::Decided(self.store(workspace, &proposal).await.map(Resolved::Stored)),
        };
        Answer { number: ask.number, found }
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        shared_client().request(method, format!("{}{path}", self.address)).timeout(REQUEST_TIMEOUT)
    }

    async fn reach(&self, request: RequestBuilder, identity: Option<Identity<'_>>) -> Result<(StatusCode, String), Refusal> {
        let request = match identity {
            None => request,
            Some(Identity { actor, kind, run }) => request
                .header("x-hsk-actor-id", actor)
                .header("x-hsk-actor-kind", kind)
                .header("x-hsk-kernel-task-run-id", run)
                .header("x-hsk-session-run-id", "native-editor-session"),
        };
        let response = AuthenticatedRequest::new(shared_client(), self.account.clone(), request).send().await;
        let response = response.map_err(Refusal::Failed)?;
        let status = response.status();
        let body = response.text().await.map_err(|error| Refusal::Failed(format!("status {status}: {error}")))?;
        Ok((status, body))
    }

    async fn list(&self, workspace: &str) -> Result<Vec<Waiting>, Refusal> {
        #[derive(Deserialize)]
        struct Row {
            proposal_id: String,
            workspace_id: String,
            status: Stage,
            review_gated: bool,
            created_at: String,
            #[serde(default)]
            proposal: Value,
        }
        let path = format!("/workspaces/{workspace}/memory/proposals?limit=200");
        let (status, body) = self.reach(self.request(Method::GET, &path), None).await?;
        let mut waiting = Vec::new();
        for row in read::<Vec<Row>>("review list", status, &body)? {
            if row.workspace_id != workspace || !row.review_gated || !is_id(&row.proposal_id) || !is_time(&row.created_at) {
                return Err(Refusal::Mismatch(format!(
                    "proposal list returned invalid row proposal={} workspace={} review_gated={}",
                    row.proposal_id, row.workspace_id, row.review_gated
                )));
            }
            if row.status.can_be_decided() {
                waiting.push(Waiting {
                    content: row.proposal["content"].as_str().map(str::to_owned),
                    proposal_id: row.proposal_id,
                    stage: row.status,
                    created_at: row.created_at,
                });
            }
        }
        waiting.sort_by_key(|waiting| waiting.stage != Stage::Approved);
        Ok(waiting)
    }

    async fn send(&self, proposal: &Proposal) -> Result<Accepted, Refusal> {
        let workspace = &proposal.source.workspace_id;
        let path = format!("/workspaces/{workspace}/memory/proposals");
        let mut body = json!({
            "class": proposal.class,
            "content": proposal.content,
            "source": proposal.source,
            "review_gated": true,
            "actor_id": proposal.actor_id,
        });
        if let Some(document) = &proposal.document {
            body["source_document_content"] = json!(document);
        }
        let run = format!("native-editor-fems-propose-{workspace}");
        let identity = Identity { actor: &proposal.actor_id, kind: "human", run };
        let (status, body) = self.reach(self.request(Method::POST, &path).json(&body), Some(identity)).await?;
        if status == StatusCode::NOT_FOUND {
            return Err(Refusal::NoRoute(path));
        }
        let accepted: Accepted = read("proposal", status, &body)?;
        let complete = is_id(&accepted.proposal_id)
            && is_time(&accepted.created_at)
            && is_id(&accepted.flight_recorder_event_id);
        complete.then_some(accepted).ok_or_else(|| Refusal::Mismatch("the acceptance of the proposal is incomplete".into()))
    }

    async fn decide(&self, workspace: &str, proposal: &str, decision: Decision) -> Result<Resolved, Refusal> {
        let path = format!("/workspaces/{workspace}/memory/proposals/{proposal}/review");
        let body = json!({
            "decision": decision,
            "reviewer_kind": "user",
            "reason": format!("Native editor operator {} decision", decision.wire()),
        });
        let identity = Identity { actor: REVIEWER, kind: "operator", run: format!("native-editor-fems-review-{workspace}") };
        let (status, body) = self.reach(self.request(Method::POST, &path).json(&body), Some(identity)).await?;
        if status == StatusCode::NOT_FOUND {
            let answer: Value = serde_json::from_str(&body).unwrap_or_default();
            let gone = answer["error"] == "not_found" && answer["detail"] == "memory proposal in workspace";
            return Err(if gone { Refusal::Gone } else { Refusal::Failed(format!("review route status 404: {body}")) });
        }
        let reviewed: Reviewed = read_decision("review", status, &body)?;
        let principal = self.account.as_ref().map_or("", |account| account.principal_id.as_str());
        let fits = reviewed.proposal_id == proposal
            && reviewed.decision == decision
            && matches!(
                (decision, reviewed.status),
                (Decision::Approved, Stage::Approved | Stage::Committed) | (Decision::Rejected, Stage::Rejected)
            )
            && reviewed.reviewer_kind == "user"
            && !principal.is_empty()
            && reviewed.actor_id == principal
            && reviewed.correlation_id == format!("fems-memory-proposal-review:{proposal}")
            && is_ledger_event(&reviewed.event_ledger_event_id)
            && is_id(&reviewed.flight_recorder_event_id)
            && is_time(&reviewed.reviewed_at);
        if !fits {
            return Err(Refusal::Mismatch("the answer is not about this decision of this person".into()));
        }
        match decision {
            Decision::Rejected => Ok(Resolved::Rejected(reviewed)),
            Decision::Approved => self.store(workspace, proposal).await.map(Resolved::Stored),
        }
    }

    async fn store(&self, workspace: &str, proposal: &str) -> Result<Committed, Refusal> {
        let path = format!("/workspaces/{workspace}/memory/proposals/{proposal}/commit");
        let identity = Identity { actor: REVIEWER, kind: "operator", run: format!("native-editor-fems-commit-{workspace}") };
        let (status, body) = self.reach(self.request(Method::POST, &path), Some(identity)).await?;
        if status == StatusCode::NOT_FOUND {
            return Err(Refusal::Gone);
        }
        #[derive(Deserialize)]
        struct Answer {
            #[serde(flatten)]
            stored: Committed,
            commit_report: Report,
        }
        #[derive(Deserialize)]
        struct Report {
            commit_id: String,
            source_proposal_id: String,
            applied_ops: Vec<Applied>,
        }
        #[derive(Deserialize)]
        struct Applied {
            op: String,
            memory_id: String,
            status: String,
        }
        let Answer { stored, commit_report: report } = read_decision("commit", status, &body)?;
        let applied = matches!(&report.applied_ops[..], [Applied { op, memory_id, status }]
            if op == "add" && status == "applied" && *memory_id == stored.memory_id);
        let complete = stored.proposal_id == proposal
            && stored.status == Stage::Committed
            && applied
            && report.source_proposal_id == proposal
            && report.commit_id == stored.commit_id
            && [&stored.commit_id, &stored.memory_id, &stored.memory_pack_id, &stored.flight_recorder_event_id]
                .into_iter()
                .all(|id| is_id(id))
            && is_ledger_event(&stored.event_ledger_event_id)
            && is_time(&stored.committed_at);
        complete.then_some(stored).ok_or_else(|| Refusal::Mismatch("the answer does not prove that it is stored".into()))
    }
}

fn read_decision<T: DeserializeOwned>(what: &str, status: StatusCode, body: &str) -> Result<T, Refusal> {
    match status {
        StatusCode::CONFLICT => Err(Refusal::Conflict(body.to_owned())),
        _ => read(what, status, body),
    }
}

fn read<T: DeserializeOwned>(what: &str, status: StatusCode, body: &str) -> Result<T, Refusal> {
    match status {
        status if !status.is_success() => Err(Refusal::Failed(format!("{what} status {}: {body}", status.as_u16()))),
        _ => serde_json::from_str(body).map_err(|error| Refusal::Failed(format!("{what} decode: {error}"))),
    }
}

fn is_id(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|id| !id.is_nil())
}

fn is_ledger_event(text: &str) -> bool {
    text.strip_prefix("KE-").is_some_and(is_id)
}

fn is_time(text: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(text).is_ok()
}
