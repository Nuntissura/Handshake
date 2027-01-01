//! `ValidationRun` lifecycle types.
//!
//! A `ValidationRun` is the durable record of one execution of the validation
//! runner against a single candidate. It carries a `ValidationRunStatus`
//! lifecycle (Queued -> Running -> Completed | Aborted) plus enough metadata
//! for receipts to correlate ledger events.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::kernel::kb003_schemas::SCHEMA_KERNEL_VALIDATION_RUN_V1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ValidationRunStatus {
    Queued,
    Running,
    Completed,
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationRun {
    pub schema_version: String,
    pub run_id: Uuid,
    pub candidate_id: String,
    pub session_id: String,
    pub task_id: String,
    pub status: ValidationRunStatus,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    /// Artifact-ref strings (resolved by the artifact bundle in `report.rs`).
    pub artifact_refs: Vec<String>,
    /// MT-049: present when this run is a *replay* of an earlier run.
    /// Carries the original `run_id` so the EventLedger and `ValidationReport`
    /// can link the replay to its source without scanning artifact_refs.
    /// `None` for fresh, non-replay runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_run_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationRunError {
    InvalidTransition {
        from: ValidationRunStatus,
        to: ValidationRunStatus,
    },
    EmptyField(&'static str),
}

impl std::fmt::Display for ValidationRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidTransition { from, to } => {
                write!(f, "invalid ValidationRun transition: {from:?} -> {to:?}")
            }
            Self::EmptyField(name) => write!(f, "ValidationRun.{name} must not be empty"),
        }
    }
}

impl std::error::Error for ValidationRunError {}

impl ValidationRun {
    pub fn new(
        candidate_id: impl Into<String>,
        session_id: impl Into<String>,
        task_id: impl Into<String>,
    ) -> Result<Self, ValidationRunError> {
        let candidate_id = candidate_id.into();
        if candidate_id.trim().is_empty() {
            return Err(ValidationRunError::EmptyField("candidate_id"));
        }
        let session_id = session_id.into();
        if session_id.trim().is_empty() {
            return Err(ValidationRunError::EmptyField("session_id"));
        }
        let task_id = task_id.into();
        if task_id.trim().is_empty() {
            return Err(ValidationRunError::EmptyField("task_id"));
        }
        Ok(Self {
            schema_version: SCHEMA_KERNEL_VALIDATION_RUN_V1.to_string(),
            run_id: Uuid::now_v7(),
            candidate_id,
            session_id,
            task_id,
            status: ValidationRunStatus::Queued,
            created_at: Utc::now(),
            completed_at: None,
            artifact_refs: Vec::new(),
            original_run_id: None,
        })
    }

    /// MT-049: construct a replay of an existing run. The new run gets a
    /// fresh `run_id` and `created_at`, but carries `original.run_id` in
    /// `original_run_id` so the EventLedger and projection layers can link
    /// replay to source without scanning artifact_refs.
    ///
    /// The replay copies `candidate_id` from the original (replays MUST target
    /// the same candidate) but accepts fresh `session_id` / `task_id` because
    /// the replay typically happens in a different governed session.
    pub fn replay_of(
        original: &ValidationRun,
        session_id: impl Into<String>,
        task_id: impl Into<String>,
    ) -> Result<Self, ValidationRunError> {
        let session_id = session_id.into();
        if session_id.trim().is_empty() {
            return Err(ValidationRunError::EmptyField("session_id"));
        }
        let task_id = task_id.into();
        if task_id.trim().is_empty() {
            return Err(ValidationRunError::EmptyField("task_id"));
        }
        Ok(Self {
            schema_version: SCHEMA_KERNEL_VALIDATION_RUN_V1.to_string(),
            run_id: Uuid::now_v7(),
            candidate_id: original.candidate_id.clone(),
            session_id,
            task_id,
            status: ValidationRunStatus::Queued,
            created_at: Utc::now(),
            completed_at: None,
            artifact_refs: Vec::new(),
            original_run_id: Some(original.run_id),
        })
    }

    /// True iff this run is a replay (i.e. carries an `original_run_id`).
    pub fn is_replay(&self) -> bool {
        self.original_run_id.is_some()
    }

    pub fn start(&mut self) -> Result<(), ValidationRunError> {
        if self.status != ValidationRunStatus::Queued {
            return Err(ValidationRunError::InvalidTransition {
                from: self.status.clone(),
                to: ValidationRunStatus::Running,
            });
        }
        self.status = ValidationRunStatus::Running;
        Ok(())
    }

    pub fn complete(&mut self) -> Result<(), ValidationRunError> {
        if self.status != ValidationRunStatus::Running {
            return Err(ValidationRunError::InvalidTransition {
                from: self.status.clone(),
                to: ValidationRunStatus::Completed,
            });
        }
        self.status = ValidationRunStatus::Completed;
        self.completed_at = Some(Utc::now());
        Ok(())
    }

    pub fn abort(&mut self) -> Result<(), ValidationRunError> {
        if matches!(
            self.status,
            ValidationRunStatus::Completed | ValidationRunStatus::Aborted
        ) {
            return Err(ValidationRunError::InvalidTransition {
                from: self.status.clone(),
                to: ValidationRunStatus::Aborted,
            });
        }
        self.status = ValidationRunStatus::Aborted;
        self.completed_at = Some(Utc::now());
        Ok(())
    }

    pub fn attach_artifact(&mut self, artifact_ref: impl Into<String>) {
        self.artifact_refs.push(artifact_ref.into());
    }
}
