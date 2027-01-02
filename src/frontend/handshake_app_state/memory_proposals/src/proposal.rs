//! What is proposed, and where it came from.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryClass {
    #[default]
    Episodic,
    Semantic,
    Procedural,
}

impl MemoryClass {
    pub const ORDER: [Self; 3] = [Self::Episodic, Self::Semantic, Self::Procedural];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Episodic => "episodic",
            Self::Semantic => "semantic",
            Self::Procedural => "procedural",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Episodic => "Episodic",
            Self::Semantic => "Semantic",
            Self::Procedural => "Procedural",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Source {
    pub document_id: String,
    /// The place in the document, in bytes.
    pub selection_start: usize,
    pub selection_end: usize,
    pub content_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_content_hash: Option<String>,
    pub pane_id: String,
    pub workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub class: MemoryClass,
    pub content: String,
    pub source: Source,
    /// The whole document, when the backend does not have its current text.
    pub document: Option<String>,
    pub actor_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftError {
    NoSelection,
    NoDocument { pane: String },
    Empty,
    Range { start: usize, end: usize, bytes: usize },
}

impl fmt::Display for DraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSelection => f.write_str("no selection to propose to memory"),
            Self::NoDocument { pane } => write!(f, "selection in pane {pane} has no authoritative active document identity"),
            Self::Empty => f.write_str("memory proposal selection must not be empty"),
            Self::Range { start, end, bytes } => {
                write!(f, "selection byte range {start}..{end} does not cover the {bytes}-byte content")
            }
        }
    }
}

impl Proposal {
    pub fn checked(self) -> Result<Self, DraftError> {
        let Source { selection_start: start, selection_end: end, ref document_id, ref pane_id, .. } = self.source;
        if document_id.trim().is_empty() {
            return Err(DraftError::NoDocument { pane: pane_id.clone() });
        }
        if self.content.is_empty() {
            return Err(DraftError::Empty);
        }
        match end.checked_sub(start) == Some(self.content.len()) {
            true => Ok(self),
            false => Err(DraftError::Range { start, end, bytes: self.content.len() }),
        }
    }
}

/// How far a proposal is, as the backend says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    PendingReview,
    Approved,
    Rejected,
    Committed,
}

impl Stage {
    pub fn wire(self) -> &'static str {
        match self {
            Self::PendingReview => "pending_review",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Committed => "committed",
        }
    }

    pub fn can_be_decided(self) -> bool {
        matches!(self, Self::PendingReview | Self::Approved)
    }
}

/// A proposal that waits for a decision, or that is approved and not stored yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub proposal_id: String,
    pub stage: Stage,
    pub created_at: String,
    /// The proposed text. Without it the window offers no approval outside "Details".
    pub content: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Accepted {
    pub proposal_id: String,
    pub status: Stage,
    pub created_at: String,
    pub flight_recorder_event_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Reviewed {
    pub proposal_id: String,
    pub status: Stage,
    pub decision: Decision,
    pub reviewer_kind: String,
    pub actor_id: String,
    pub correlation_id: String,
    pub event_ledger_event_id: String,
    pub flight_recorder_event_id: String,
    pub reviewed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Committed {
    pub proposal_id: String,
    pub status: Stage,
    pub commit_id: String,
    pub memory_id: String,
    pub memory_pack_id: String,
    pub memory_pack_hash: String,
    pub commit_report_hash: String,
    pub event_ledger_event_id: String,
    pub flight_recorder_event_id: String,
    pub committed_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Approved,
    Rejected,
}

impl Decision {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The backend has no such route, so nothing can have been stored.
    NoRoute(String),
    Gone,
    Conflict(String),
    /// The answer is about something else, or it is incomplete.
    Mismatch(String),
    Failed(String),
}

impl Refusal {
    /// Another try on the same proposal makes no sense.
    pub fn is_final(&self) -> bool {
        matches!(self, Self::Gone | Self::Conflict(_) | Self::Mismatch(_))
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRoute(path) => write!(f, "FEMS proposal write endpoint not present in this build (probed {path})"),
            Self::Gone => f.write_str("FEMS proposal is no longer available for review"),
            Self::Conflict(reason) => write!(f, "FEMS proposal already has a conflicting review: {reason}"),
            Self::Mismatch(reason) => write!(f, "FEMS proposal review acknowledgement mismatch: {reason}"),
            Self::Failed(reason) => write!(f, "proposal submit failed: {reason}"),
        }
    }
}
