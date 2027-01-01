//! ACE Runtime Module (§2.6.6.7.14)
//!
//! Implements the Retrieval Correctness & Efficiency contract (ACE-RAG-001).
//! This module provides:
//! - QueryPlan and RetrievalTrace schemas
//! - AceRuntimeValidator trait and 4 required Guards
//! - Deterministic retrieval algorithms
//!
//! Spec Reference: Handshake_Master_Spec_v02.113 §2.6.6.7.14

pub mod validators;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

// ============================================================================
// Error Types (ACE-001 through ACE-006)
// ============================================================================

/// ACE Runtime errors with stable error codes for debugging.
/// See the governance runbook for error resolution guidance.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum AceError {
    #[error("ACE-001: Budget exceeded: {field} ({actual} > {max})")]
    BudgetExceeded {
        field: String,
        actual: u32,
        max: u32,
    },

    #[error("ACE-002: Context pack stale: pack_id={pack_id}, source_hash mismatch")]
    ContextPackStale { pack_id: Uuid },

    #[error("ACE-003: Index drift detected: {details}")]
    IndexDrift { details: String },

    #[error("ACE-004: Cache key missing in strict mode: stage={stage}")]
    CacheKeyMissing { stage: String },

    #[error("ACE-005: Query plan required but not provided")]
    QueryPlanRequired,

    #[error("ACE-006: Validation failed: {message}")]
    ValidationFailed { message: String },

    #[error("ACE-007: Provenance missing for evidence: {candidate_id}")]
    ProvenanceMissing { candidate_id: String },

    #[error("ACE-008: Truncation required but flag not set: span at {source_id}")]
    TruncationFlagMissing { source_id: String },

    #[error("ACE-009: Determinism violation: {reason}")]
    DeterminismViolation { reason: String },

    #[error("ACE-010: Inline delta exceeds limit: {actual} > {limit} chars")]
    InlineDeltaExceeded { actual: u32, limit: u32 },

    #[error("ACE-011: Compaction schema violation: {reason}")]
    CompactionSchemaViolation { reason: String },

    #[error("ACE-012: Memory promotion blocked: {reason}")]
    MemoryPromotionBlocked { reason: String },

    #[error("ACE-013: Cloud leakage blocked: {reason}")]
    CloudLeakageBlocked { reason: String },

    #[error(
        "ACE-014: Prompt injection detected: pattern={pattern}, offset={offset}, context={context}"
    )]
    PromptInjectionDetected {
        pattern: String,
        offset: usize,
        context: String,
    },

    #[error("ACE-015: Job boundary violation: {field} changed from {original} to {current}")]
    JobBoundaryViolation {
        field: String,
        original: String,
        current: String,
    },

    #[error("ACE-016: Local payload violation: {reason}")]
    LocalPayloadViolation { reason: String },
}

// ============================================================================
// Core Types (foundational - to be extended in separate WPs)
// ============================================================================

/// SHA256 hash as hex string
pub type Hash = String;

/// Reference to a source document with its content hash for drift detection
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct SourceRef {
    pub source_id: Uuid,
    pub source_hash: Hash,
}

impl SourceRef {
    pub fn new(source_id: Uuid, source_hash: Hash) -> Self {
        Self {
            source_id,
            source_hash,
        }
    }

    /// Create a canonical string representation for tie-breaking
    pub fn canonical_id(&self) -> String {
        format!("source:{}:{}", self.source_id, self.source_hash)
    }
}

/// Reference to an entity in the knowledge graph
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct EntityRef {
    pub entity_id: Uuid,
    pub entity_type: String,
}

impl EntityRef {
    pub fn new(entity_id: Uuid, entity_type: String) -> Self {
        Self {
            entity_id,
            entity_type,
        }
    }

    /// Create a canonical string representation for tie-breaking
    pub fn canonical_id(&self) -> String {
        format!("entity:{}:{}", self.entity_id, self.entity_type)
    }
}

/// Handle to a stored artifact (ContextPack payload, etc.)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct ArtifactHandle {
    pub artifact_id: Uuid,
    pub path: String,
}

impl ArtifactHandle {
    pub fn new(artifact_id: Uuid, path: String) -> Self {
        Self { artifact_id, path }
    }

    /// Create a canonical string representation for tie-breaking
    pub fn canonical_id(&self) -> String {
        format!("artifact:{}:{}", self.artifact_id, self.path)
    }
}

// ============================================================================
// Front End Memory System (FEMS) v0.1 Contracts (Spec v02.138)
// ============================================================================

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MemoryPolicy {
    Ephemeral,
    SessionScoped,
    #[default]
    WorkspaceScoped,
}

impl MemoryPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            MemoryPolicy::Ephemeral => "EPHEMERAL",
            MemoryPolicy::SessionScoped => "SESSION_SCOPED",
            MemoryPolicy::WorkspaceScoped => "WORKSPACE_SCOPED",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum MemoryMutationOp {
    Add,
    Update,
    Supersede,
    Invalidate,
    Tombstone,
}

// Spec §2.6.6.2.3 / §2.6.6.6.6: scope is expressed as EntityRef pointers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct FemsEntityRef {
    pub artefact_type: String,
    pub artefact_id: Uuid,
    pub selector: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum FemsSourceRefKind {
    Span,
    JobStep,
    Artifact,
    Entity,
    DocBlock,
    Kv,
}

// Spec §2.6.6.7.2: canonical provenance pointer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct FemsSourceRef {
    pub kind: FemsSourceRefKind,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<Hash>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classification: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPackDeterminismMode {
    Strict,
    Replay,
    BestEffort,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryPackBudgets {
    pub max_tokens: u32,
    pub max_items: u32,
    pub max_items_per_type: std::collections::BTreeMap<String, u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryWritePolicy {
    pub allow_procedural: bool,
    pub require_human_review: bool,
    pub max_ops: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryWriteOp {
    pub op: MemoryMutationOp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<String>,
    pub item: PartialMemoryItem,
    pub rationale: String,
    pub confidence: f64,
    pub requires_review: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryWriteProposal {
    pub schema_version: String,
    pub proposal_id: String,
    pub created_at: String,
    pub created_by_job_id: String,
    pub scope_refs: Vec<FemsEntityRef>,
    pub source_refs: Vec<FemsSourceRef>,
    pub policy: MemoryWritePolicy,
    pub ops: Vec<MemoryWriteOp>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryCommitOpStatus {
    Applied,
    Skipped,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryCommitAppliedOp {
    pub op: MemoryMutationOp,
    pub memory_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_version: Option<u32>,
    pub status: MemoryCommitOpStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPackRebuildHintReason {
    MemoryChanged,
    PolicyChanged,
    DriftDetected,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryPackRebuildHint {
    pub scope_ref: FemsEntityRef,
    pub reason: MemoryPackRebuildHintReason,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryCommitReport {
    pub schema_version: String,
    pub commit_id: String,
    pub created_at: String,
    pub source_proposal_id: String,
    pub applied_ops: Vec<MemoryCommitAppliedOp>,
    pub warnings: Vec<String>,
    pub pack_rebuild_hints: Vec<MemoryPackRebuildHint>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryPackItem {
    pub memory_id: String,
    pub memory_class: String,
    #[serde(rename = "type")]
    pub item_type: String,
    pub summary: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured: Option<Value>,
    pub trust_level: String,
    pub confidence: f64,
    pub scope_refs: Vec<FemsEntityRef>,
    pub source_refs: Vec<FemsSourceRef>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct MemoryItemProvenance {
    #[serde(default)]
    pub source_refs: Vec<FemsSourceRef>,
    #[serde(default)]
    pub created_by_job_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct PartialMemoryItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_class: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub item_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_refs: Option<Vec<FemsEntityRef>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<MemoryItemProvenance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classification: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryPack {
    pub schema_version: String,
    pub pack_id: String,
    pub generated_at: String,
    pub determinism_mode: MemoryPackDeterminismMode,
    pub memory_policy: MemoryPolicy,
    pub scope_refs: Vec<FemsEntityRef>,
    pub budgets: MemoryPackBudgets,
    pub items: Vec<MemoryPackItem>,
    pub token_estimate: u32,
    pub memory_pack_hash: String,
    pub warnings: Vec<String>,
}

impl MemoryWriteProposal {
    pub fn compute_hash(&self) -> Result<Hash, serde_json::Error> {
        let value = serde_json::to_value(self)?;
        Ok(crate::llm::sha256_hex(
            crate::llm::canonical_json_bytes_nfc(&value).as_slice(),
        ))
    }
}

impl MemoryCommitReport {
    pub fn compute_hash(&self) -> Result<Hash, serde_json::Error> {
        let value = serde_json::to_value(self)?;
        Ok(crate::llm::sha256_hex(
            crate::llm::canonical_json_bytes_nfc(&value).as_slice(),
        ))
    }
}

impl MemoryPack {
    pub fn compute_hash(&self) -> Result<Hash, serde_json::Error> {
        let mut value = serde_json::to_value(self)?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("memory_pack_hash".to_string(), Value::Null);
        }
        Ok(crate::llm::sha256_hex(
            crate::llm::canonical_json_bytes_nfc(&value).as_slice(),
        ))
    }
}

// ============================================================================
// QueryPlan Types (§2.6.6.7.14.5)
// ============================================================================

/// Classification of query intent for routing decisions
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum QueryKind {
    FactLookup,
    Summarize,
    Compare,
    Transform,
    Export,
    #[default]
    Unknown,
}

/// Determinism mode for retrieval operations
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeterminismMode {
    /// Retrieval MUST be deterministic (or deterministic approximation with fixed seed)
    #[default]
    Strict,
    /// Retrieval MAY be approximate, but candidate list and selection inputs are persisted
    Replay,
}

/// Data store types for retrieval routing
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum StoreKind {
    /// Mechanical compaction artifacts (preferred)
    ContextPacks,
    /// Knowledge graph (prefilter candidate entity sets)
    KnowledgeGraph,
    /// Shadow workspace lexical search (high-precision)
    ShadowWsLexical,
    /// Shadow workspace vector search (semantic recall)
    ShadowWsVector,
    /// Local web cache (only if cached or external fetch allowed)
    LocalWebCache,
    /// Bounded read escalation (resolve ambiguity)
    BoundedReadOnly,
}

/// A step in the retrieval route
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RouteStep {
    /// Which store to query
    pub store: StoreKind,
    /// Human-readable purpose (logged, not executed as code)
    pub purpose: String,
    /// Maximum candidates to retrieve from this step
    pub max_candidates: u32,
    /// If true, failure is a hard error, not a silent skip
    pub required: bool,
}

impl RouteStep {
    pub fn new(
        store: StoreKind,
        purpose: impl Into<String>,
        max_candidates: u32,
        required: bool,
    ) -> Self {
        Self {
            store,
            purpose: purpose.into(),
            max_candidates,
            required,
        }
    }
}

/// Budget constraints for retrieval operations (§2.6.6.7.14.5)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RetrievalBudgets {
    /// Maximum total evidence tokens in final context
    pub max_total_evidence_tokens: u32,
    /// Maximum total snippets across all sources
    pub max_snippets_total: u32,
    /// Maximum snippets from a single source
    pub max_snippets_per_source: u32,
    /// Maximum candidates to consider total
    pub max_candidates_total: u32,
    /// Maximum tokens per bounded read
    pub max_read_tokens: u32,
    /// Maximum tool calls during retrieval
    pub max_tool_calls: u32,
    /// Maximum candidates for reranking
    pub max_rerank_candidates: u32,
    /// Character limit for inline tool delta output
    pub tool_delta_inline_char_limit: u32,
}

impl Default for RetrievalBudgets {
    fn default() -> Self {
        Self {
            max_total_evidence_tokens: 4000,
            max_snippets_total: 20,
            max_snippets_per_source: 3,
            max_candidates_total: 100,
            max_read_tokens: 500,
            max_tool_calls: 5,
            max_rerank_candidates: 50,
            tool_delta_inline_char_limit: 2000,
        }
    }
}

impl RetrievalBudgets {
    /// Compute a deterministic hash of the budgets for cache key
    pub fn compute_hash(&self) -> Hash {
        let json = serde_json::to_string(self).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(json.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// Check if budgets are valid (non-zero where required)
    pub fn validate(&self) -> Result<(), AceError> {
        if self.max_total_evidence_tokens == 0 {
            return Err(AceError::ValidationFailed {
                message: "max_total_evidence_tokens must be > 0".to_string(),
            });
        }
        if self.max_read_tokens == 0 {
            return Err(AceError::ValidationFailed {
                message: "max_read_tokens must be > 0".to_string(),
            });
        }
        Ok(())
    }
}

/// Minimum trust level for evidence
#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Default, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum TrustLevel {
    Low,
    #[default]
    Medium,
    High,
}

/// Time range filter for retrieval
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct TimeRange {
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
}

/// View mode for Lens-style retrieval + output (spec Addendum 2.4)
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, Hash)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ViewMode {
    #[default]
    Nsfw,
    Sfw,
}

/// Content tier for a candidate/result (spec §11.2)
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ContentTier {
    Sfw,
    AdultSoft,
    AdultExplicit,
}

/// Projection kind marker for SFW-projected output (spec §11.3)
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ProjectionKind {
    Sfw,
}

/// Filters for retrieval operations (§2.6.6.7.14.5)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct RetrievalFilters {
    /// Whether external web fetches are allowed
    pub allow_external_fetch: bool,
    /// Minimum trust level for evidence
    pub trust_min: TrustLevel,
    /// View mode (SFW/NSFW). In SFW, unknown content_tier is default-deny (hard drop).
    pub view_mode: ViewMode,
    /// Allowlist of content tiers (None = all allowed)
    pub content_tier_allowlist: Option<Vec<String>>,
    /// Allowlist of consent profiles (None = all allowed)
    pub consent_profile_allowlist: Option<Vec<String>>,
    /// Allowlist of entity types (None = all allowed)
    pub entity_types_allowlist: Option<Vec<String>>,
    /// Time range filter
    pub time_range: Option<TimeRange>,
}

impl RetrievalFilters {
    /// Compute a deterministic hash of the filters for cache key
    pub fn compute_hash(&self) -> Hash {
        let json = serde_json::to_string(self).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(json.as_bytes());
        hex::encode(hasher.finalize())
    }
}

/// Query plan for retrieval operations (§2.6.6.7.14.5)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryPlan {
    /// Unique identifier for this plan
    pub plan_id: Uuid,
    /// When the plan was created
    pub created_at: DateTime<Utc>,
    /// The original query text
    pub query_text: String,
    /// Classification of query intent
    pub query_kind: QueryKind,
    /// Ordered list of retrieval steps
    pub route: Vec<RouteStep>,
    /// Budget constraints
    pub budgets: RetrievalBudgets,
    /// Filter constraints
    pub filters: RetrievalFilters,
    /// Determinism mode (strict or replay)
    pub determinism_mode: DeterminismMode,
    /// Policy identifier for this retrieval
    pub policy_id: String,
    /// Plan version for tracking changes
    pub version: u32,
}

impl QueryPlan {
    /// Create a new query plan
    pub fn new(query_text: String, query_kind: QueryKind, policy_id: String) -> Self {
        Self {
            plan_id: Uuid::now_v7(),
            created_at: Utc::now(),
            query_text,
            query_kind,
            route: Vec::new(),
            budgets: RetrievalBudgets::default(),
            filters: RetrievalFilters::default(),
            determinism_mode: DeterminismMode::Strict,
            policy_id,
            version: 1,
        }
    }

    /// Create default routing policy per §2.6.6.7.14.6
    pub fn with_default_route(mut self) -> Self {
        self.route = vec![
            RouteStep::new(
                StoreKind::ContextPacks,
                "Primary: mechanical compactions",
                20,
                false,
            ),
            RouteStep::new(
                StoreKind::KnowledgeGraph,
                "Secondary: entity prefilter",
                50,
                false,
            ),
            RouteStep::new(
                StoreKind::ShadowWsLexical,
                "Tertiary: high-precision lexical",
                30,
                false,
            ),
            RouteStep::new(
                StoreKind::ShadowWsVector,
                "Quaternary: semantic recall",
                30,
                false,
            ),
            RouteStep::new(StoreKind::LocalWebCache, "Cached web content", 10, false),
            RouteStep::new(
                StoreKind::BoundedReadOnly,
                "Escalation: resolve ambiguity",
                5,
                false,
            ),
        ];
        self
    }

    /// Compute normalized query hash per §2.6.6.7.14.6(B)
    pub fn compute_normalized_query_hash(&self) -> Hash {
        let normalized = normalize_query(&self.query_text);
        let mut hasher = Sha256::new();
        hasher.update(normalized.as_bytes());
        hex::encode(hasher.finalize())
    }
}

/// Normalize a query string per §2.6.6.7.14.6(B)
/// - Trims leading/trailing whitespace
/// - Collapses internal whitespace runs to single spaces
/// - NFC normalizes unicode
/// - Lowercases using Unicode casefold
/// - Strips control characters
///
/// INVARIANT: Uses ASCII-only whitespace definition for collapse to ensure
/// total determinism across all environments [CX-573E].
pub fn normalize_query(query: &str) -> String {
    use caseless::default_case_fold_str;
    use unicode_normalization::UnicodeNormalization;

    // ASCII whitespace - fixed definition for deterministic behavior
    fn is_ascii_ws(c: char) -> bool {
        matches!(c, ' ' | '\t' | '\n' | '\r')
    }

    // Step 1: NFC normalize, convert whitespace to space, strip non-whitespace control chars
    // Per spec §2.6.6.7.14.6(B):
    // - "collapses internal whitespace runs to single spaces" (whitespace includes \t \n \r)
    // - "strips control characters" (non-whitespace control chars like NUL, BEL, etc.)
    let normalized: String = query
        .nfc() // NFC normalize unicode
        .filter_map(|c| {
            if c.is_whitespace() {
                // Convert all Unicode whitespace (including \t \n \r) to ASCII space
                Some(' ')
            } else if c.is_control() {
                // Strip non-whitespace control characters (NUL, BEL, BS, etc.)
                None
            } else {
                Some(c)
            }
        })
        .collect();

    // Step 2: Apply Unicode casefold (spec: "lowercases using Unicode casefold")
    let casefolded = default_case_fold_str(&normalized);

    // Step 3: Deterministic ASCII-only whitespace collapse
    let mut result = String::with_capacity(casefolded.len());
    let mut prev_was_space = true; // Starts true to trim leading whitespace

    for c in casefolded.chars() {
        if is_ascii_ws(c) {
            if !prev_was_space {
                result.push(' ');
                prev_was_space = true;
            }
        } else {
            result.push(c);
            prev_was_space = false;
        }
    }

    // Trim trailing space if present
    if result.ends_with(' ') {
        result.pop();
    }

    result
}

// ============================================================================
// RetrievalCandidate Types (§2.6.6.7.14.5)
// ============================================================================

/// Kind of candidate reference
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    SourceRef,
    EntityRef,
    ArtifactHandle,
}

/// Scores for a retrieval candidate
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct CandidateScores {
    /// Lexical (BM25/TF-IDF) score
    pub lexical: Option<f64>,
    /// Vector similarity score
    pub vector: Option<f64>,
    /// Graph traversal score
    pub graph: Option<f64>,
    /// ContextPack score (1.0 for fresh, 0.0 otherwise)
    pub pack: Option<f64>,
    /// Trust adjustment factor
    pub trust_adjust: Option<f64>,
}

impl CandidateScores {
    /// Compute base score per §2.6.6.7.14.6(D)
    /// base_score = pack_score + trust_adjust + max(lexical, vector, graph)
    pub fn compute_base_score(&self) -> f64 {
        let pack = self.pack.unwrap_or(0.0);
        let trust = self.trust_adjust.unwrap_or(0.0);
        let max_retrieval = self
            .lexical
            .unwrap_or(0.0)
            .max(self.vector.unwrap_or(0.0))
            .max(self.graph.unwrap_or(0.0));
        pack + trust + max_retrieval
    }
}

/// Union type for candidate references
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CandidateRef {
    Source(SourceRef),
    Entity(EntityRef),
    Artifact(ArtifactHandle),
}

impl CandidateRef {
    /// Get canonical ID string for tie-breaking
    pub fn canonical_id(&self) -> String {
        match self {
            CandidateRef::Source(r) => r.canonical_id(),
            CandidateRef::Entity(r) => r.canonical_id(),
            CandidateRef::Artifact(r) => r.canonical_id(),
        }
    }
}

/// A candidate retrieved during search
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalCandidate {
    /// Stable identifier for this candidate
    pub candidate_id: String,
    /// Kind of reference
    pub kind: CandidateKind,
    /// The actual reference
    pub candidate_ref: CandidateRef,
    /// Content tier classification (None = unknown/unclassified; default-deny in SFW)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_tier: Option<ContentTier>,
    /// Which store produced this candidate
    pub store: StoreKind,
    /// Individual score components
    pub scores: CandidateScores,
    /// Computed base score (deterministic)
    pub base_score: f64,
    /// Stable tie-break key (canonical_id of ref)
    pub tiebreak: String,
}

impl RetrievalCandidate {
    /// Create a new candidate from a source reference
    pub fn from_source(source: SourceRef, store: StoreKind, scores: CandidateScores) -> Self {
        let tiebreak = source.canonical_id();
        let base_score = scores.compute_base_score();
        Self {
            candidate_id: Uuid::now_v7().to_string(),
            kind: CandidateKind::SourceRef,
            candidate_ref: CandidateRef::Source(source),
            content_tier: None,
            store,
            scores,
            base_score,
            tiebreak,
        }
    }

    /// Create a new candidate from an entity reference
    pub fn from_entity(entity: EntityRef, store: StoreKind, scores: CandidateScores) -> Self {
        let tiebreak = entity.canonical_id();
        let base_score = scores.compute_base_score();
        Self {
            candidate_id: Uuid::now_v7().to_string(),
            kind: CandidateKind::EntityRef,
            candidate_ref: CandidateRef::Entity(entity),
            content_tier: None,
            store,
            scores,
            base_score,
            tiebreak,
        }
    }

    /// Create a new candidate from an artifact handle
    pub fn from_artifact(
        artifact: ArtifactHandle,
        store: StoreKind,
        scores: CandidateScores,
    ) -> Self {
        let tiebreak = artifact.canonical_id();
        let base_score = scores.compute_base_score();
        Self {
            candidate_id: Uuid::now_v7().to_string(),
            kind: CandidateKind::ArtifactHandle,
            candidate_ref: CandidateRef::Artifact(artifact),
            content_tier: None,
            store,
            scores,
            base_score,
            tiebreak,
        }
    }
}

// ============================================================================
// RetrievalTrace Types (§2.6.6.7.14.5)
// ============================================================================

/// Record of a route step taken during retrieval
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteTaken {
    /// Which store was queried
    pub store: StoreKind,
    /// Reason for taking this route
    pub reason: String,
    /// Whether this was a cache hit
    pub cache_hit: Option<bool>,
}

/// Reranking metadata
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RerankInfo {
    /// Whether reranking was used
    pub used: bool,
    /// Reranking method identifier
    pub method: String,
    /// Hash of rerank inputs (candidate list)
    pub inputs_hash: Hash,
    /// Hash of rerank outputs (ordered list)
    pub outputs_hash: Hash,
}

/// Diversity/de-duplication metadata
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiversityInfo {
    /// Whether diversity filtering was used
    pub used: bool,
    /// Diversity method identifier (e.g., "mmr")
    pub method: String,
    /// Lambda parameter for MMR
    pub lambda: Option<f64>,
}

/// A selected evidence item
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectedEvidence {
    /// Reference to the selected candidate
    pub candidate_ref: CandidateRef,
    /// Final rank after reranking/diversity
    pub final_rank: u32,
    /// Final score
    pub final_score: f64,
    /// Reason for selection
    pub why: String,
}

/// An extracted span from a source
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpanExtraction {
    /// Reference to the source
    pub source_ref: SourceRef,
    /// Selector used to extract the span
    pub selector: String,
    /// Start offset in characters
    pub start: u32,
    /// End offset in characters
    pub end: u32,
    /// Estimated token count
    pub token_estimate: u32,
}

/// Complete trace of a retrieval operation (§2.6.6.7.14.5)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalTrace {
    /// Unique identifier for this trace
    pub trace_id: Uuid,
    /// Reference to the query plan used
    pub query_plan_id: Uuid,
    /// Normalized query hash for caching
    pub normalized_query_hash: Hash,
    /// Routes taken during retrieval
    pub route_taken: Vec<RouteTaken>,
    /// All candidates considered
    pub candidates: Vec<RetrievalCandidate>,
    /// Reranking metadata
    pub rerank: RerankInfo,
    /// Diversity metadata
    pub diversity: DiversityInfo,
    /// Final selected evidence
    pub selected: Vec<SelectedEvidence>,
    /// Extracted spans
    pub spans: Vec<SpanExtraction>,
    /// Budgets that were applied
    pub budgets_applied: RetrievalBudgets,
    /// Filters that were applied (must include view_mode for trace auditability)
    #[serde(default)]
    pub filters_applied: RetrievalFilters,
    /// Projection markers (spec Addendum 11.3)
    #[serde(default)]
    pub projection_applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection_kind: Option<ProjectionKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection_ruleset_id: Option<String>,
    /// Flags for truncated content
    pub truncation_flags: Vec<String>,
    /// Non-fatal warnings
    pub warnings: Vec<String>,
    /// Fatal errors (retrieval may have degraded)
    pub errors: Vec<String>,
}

impl RetrievalTrace {
    /// Create a new trace for a query plan
    pub fn new(query_plan: &QueryPlan) -> Self {
        Self {
            trace_id: Uuid::now_v7(),
            query_plan_id: query_plan.plan_id,
            normalized_query_hash: query_plan.compute_normalized_query_hash(),
            route_taken: Vec::new(),
            candidates: Vec::new(),
            rerank: RerankInfo::default(),
            diversity: DiversityInfo::default(),
            selected: Vec::new(),
            spans: Vec::new(),
            budgets_applied: query_plan.budgets.clone(),
            filters_applied: query_plan.filters.clone(),
            projection_applied: false,
            projection_kind: None,
            projection_ruleset_id: None,
            truncation_flags: Vec::new(),
            warnings: Vec::new(),
            errors: Vec::new(),
        }
    }

    /// Enforce ViewMode semantics for strict SFW output (spec 11.2/11.3).
    ///
    /// - In `ViewMode::Sfw`, strict-drop any candidate/selected/span that is not `content_tier=sfw`.
    /// - `content_tier=None` is treated as non-sfw (default-deny) and dropped.
    /// - Projection is non-destructive: evidence links for remaining items are preserved.
    /// - When SFW is active, projection labeling fields are set (spec Addendum 11.3).
    pub fn apply_view_mode_hard_drop(&mut self) {
        if self.filters_applied.view_mode != ViewMode::Sfw {
            return;
        }

        self.projection_applied = true;
        self.projection_kind = Some(ProjectionKind::Sfw);
        self.projection_ruleset_id = Some("viewmode_sfw_hard_drop@v1".to_string());

        let before_candidates = self.candidates.len();
        self.candidates
            .retain(|c| c.content_tier == Some(ContentTier::Sfw));

        let allowed_candidate_refs: std::collections::HashSet<String> = self
            .candidates
            .iter()
            .map(|c| c.candidate_ref.canonical_id())
            .collect();

        let allowed_source_refs: std::collections::HashSet<String> = self
            .candidates
            .iter()
            .filter_map(|c| match &c.candidate_ref {
                CandidateRef::Source(s) => Some(s.canonical_id()),
                _ => None,
            })
            .collect();

        let before_selected = self.selected.len();
        self.selected.retain(|s| {
            let key = s.candidate_ref.canonical_id();
            allowed_candidate_refs.contains(&key)
        });

        let before_spans = self.spans.len();
        self.spans
            .retain(|s| allowed_source_refs.contains(&s.source_ref.canonical_id()));

        let dropped_candidates = before_candidates.saturating_sub(self.candidates.len());
        let dropped_selected = before_selected.saturating_sub(self.selected.len());
        let dropped_spans = before_spans.saturating_sub(self.spans.len());

        if dropped_candidates > 0 || dropped_selected > 0 || dropped_spans > 0 {
            self.warnings.push(format!(
                "view_mode_sfw_hard_drop:dropped_candidates={dropped_candidates},dropped_selected={dropped_selected},dropped_spans={dropped_spans}"
            ));
        }
    }

    /// Get total token estimate for all spans
    pub fn total_span_tokens(&self) -> u32 {
        self.spans.iter().map(|s| s.token_estimate).sum()
    }

    /// Get total selected evidence count
    pub fn selected_count(&self) -> usize {
        self.selected.len()
    }

    /// Count snippets per source (for budget enforcement)
    pub fn snippets_per_source(&self) -> std::collections::HashMap<Uuid, u32> {
        let mut counts = std::collections::HashMap::new();
        for span in &self.spans {
            *counts.entry(span.source_ref.source_id).or_insert(0) += 1;
        }
        counts
    }

    /// Check if any span exceeds max_read_tokens without truncation flag
    pub fn find_untruncated_oversized_spans(&self, max_tokens: u32) -> Vec<&SpanExtraction> {
        self.spans
            .iter()
            .filter(|span| {
                span.token_estimate > max_tokens
                    && !self
                        .truncation_flags
                        .iter()
                        .any(|f| f.contains(&span.source_ref.source_id.to_string()))
            })
            .collect()
    }
}

// ============================================================================
// CacheKey Types (§2.6.6.7.14.9)
// ============================================================================

/// Kind of cacheable artifact
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CacheKind {
    RetrievalCandidates,
    RerankOrder,
    Spans,
    PromptEnvelope,
    ContextSnapshot,
}

/// Cache key for retrieval artifacts (§2.6.6.7.14.9)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheKey {
    /// Kind of cached artifact
    pub cache_kind: CacheKind,
    /// Determinism mode
    pub determinism_mode: DeterminismMode,
    /// Policy identifier
    pub policy_id: String,
    /// Hash of normalized query
    pub query_hash: Hash,
    /// Hash of scope inputs
    pub scope_inputs_hash: Hash,
    /// Hash of budgets
    pub budgets_hash: Hash,
    /// Hash of filters
    pub filters_hash: Hash,
    /// Hash of toolchain (tool_id, tool_version, config_hash)
    pub toolchain_hash: Hash,
    /// Hash of sources (sorted source_id, source_hash pairs)
    pub sources_hash: Hash,
}

impl CacheKey {
    /// Create a cache key from a query plan
    pub fn from_plan(
        plan: &QueryPlan,
        cache_kind: CacheKind,
        scope_inputs_hash: Hash,
        toolchain_hash: Hash,
        sources_hash: Hash,
    ) -> Self {
        Self {
            cache_kind,
            determinism_mode: plan.determinism_mode,
            policy_id: plan.policy_id.clone(),
            query_hash: plan.compute_normalized_query_hash(),
            scope_inputs_hash,
            budgets_hash: plan.budgets.compute_hash(),
            filters_hash: plan.filters.compute_hash(),
            toolchain_hash,
            sources_hash,
        }
    }

    /// Compute a single hash representing this cache key
    pub fn compute_full_hash(&self) -> Hash {
        let json = serde_json::to_string(self).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(json.as_bytes());
        hex::encode(hasher.finalize())
    }
}

// ============================================================================
// ContextPack Types (§2.6.6.7.14.7) - foundational, extended in separate WP
// ============================================================================

/// Record of a built context pack
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPackRecord {
    /// Unique pack identifier
    pub pack_id: Uuid,
    /// Target source at build time
    pub target: SourceRef,
    /// Handle to the pack artifact
    pub pack_artifact: ArtifactHandle,
    /// Hashes of underlying sources at build time (spec §2.6.6.7.14.7).
    #[serde(default)]
    pub source_hashes: Vec<Hash>,
    /// Underlying sources at build time (sorted by source_id for determinism)
    #[serde(default)]
    pub source_refs: Vec<SourceRef>,
    /// When the pack was created
    pub created_at: DateTime<Utc>,
    /// Builder metadata
    pub builder: ContextPackBuilder,
    /// Canonical JSON hash of the payload artifact
    pub payload_hash: Hash,
    /// Pack version
    pub version: u32,
}

/// Builder metadata for a context pack
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPackBuilder {
    pub tool_id: String,
    pub tool_version: String,
    pub config_hash: Hash,
}

impl ContextPackRecord {
    /// Check if the pack is stale by comparing source hashes
    pub fn is_stale(&self, current_sources: &[SourceRef]) -> bool {
        // Preferred path: compare (source_id -> source_hash) deterministically.
        if !self.source_refs.is_empty() {
            if self.source_refs.len() != current_sources.len() {
                return true;
            }

            let mut old_sorted: Vec<&SourceRef> = self.source_refs.iter().collect();
            old_sorted.sort_by_key(|s| s.source_id);

            let mut current_sorted: Vec<&SourceRef> = current_sources.iter().collect();
            current_sorted.sort_by_key(|s| s.source_id);

            for (old, current) in old_sorted.iter().zip(current_sorted.iter()) {
                if old.source_id != current.source_id || old.source_hash != current.source_hash {
                    return true;
                }
            }

            // Enforce record's source_hashes[] (spec field) if present.
            if !self.source_hashes.is_empty() {
                let expected_hashes: Vec<Hash> = old_sorted
                    .iter()
                    .map(|s| (*s).source_hash.clone())
                    .collect();
                if expected_hashes != self.source_hashes {
                    return true;
                }
            }

            return false;
        }

        // Hash-only fallback (supports legacy records) - safe only for single-source packs.
        if self.source_hashes.len() == 1 && current_sources.len() == 1 {
            return self.source_hashes[0] != current_sources[0].source_hash;
        }

        true
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContextPackConstraintSeverity {
    Hard,
    Soft,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPackFactV1 {
    pub fact_id: String,
    pub text: String,
    #[serde(default)]
    pub source_refs: Vec<SourceRef>,
    pub confidence: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPackConstraintV1 {
    pub constraint_id: String,
    pub text: String,
    #[serde(default)]
    pub source_refs: Vec<SourceRef>,
    pub severity: ContextPackConstraintSeverity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPackOpenLoopV1 {
    pub loop_id: String,
    pub question: String,
    #[serde(default)]
    pub source_refs: Vec<SourceRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPackAnchorV1 {
    pub anchor_id: String,
    pub source_ref: SourceRef,
    pub excerpt_hint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPackCoverageV1 {
    pub scanned_selectors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_selectors: Option<Vec<String>>,
}

/// Canonical JSON payload persisted in `pack_artifact` (spec §2.6.6.7.14.7).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPackPayloadV1 {
    pub synopsis: String,
    #[serde(default)]
    pub facts: Vec<ContextPackFactV1>,
    #[serde(default)]
    pub constraints: Vec<ContextPackConstraintV1>,
    #[serde(default)]
    pub open_loops: Vec<ContextPackOpenLoopV1>,
    #[serde(default)]
    pub anchors: Vec<ContextPackAnchorV1>,
    pub coverage: ContextPackCoverageV1,
}

impl ContextPackPayloadV1 {
    /// Enforce provenance binding per spec §2.6.6.7.14.7.
    /// - facts: missing SourceRefs => confidence=0 (downgrade)
    /// - constraints/open_loops: missing SourceRefs => dropped
    pub fn enforce_provenance_binding(&mut self) {
        for fact in &mut self.facts {
            if fact.source_refs.is_empty() {
                fact.confidence = 0.0;
            }
        }
        self.constraints.retain(|c| !c.source_refs.is_empty());
        self.open_loops.retain(|l| !l.source_refs.is_empty());
    }

    pub fn compute_payload_hash(&self) -> Result<Hash, serde_json::Error> {
        let bytes = serde_json::to_vec_pretty(self)?;
        let mut h = Sha256::new();
        h.update(&bytes);
        Ok(hex::encode(h.finalize()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPackFreshnessPolicyV1 {
    pub regen_allowed: bool,
    pub regen_required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContextPackFreshnessDecision {
    Fresh {
        pack_id: Uuid,
    },
    Stale {
        pack_id: Uuid,
        reason: String,
    },
    Regenerated {
        old_pack_id: Uuid,
        new_pack_id: Uuid,
    },
}

// ============================================================================
// Re-exports
// ============================================================================

pub use validators::{
    // Core trait and pipeline
    AceRuntimeValidator,
    // Flight Recorder logging types (§2.6.6.7.14.12)
    AceValidationPayload,
    // New 8 security guards (§2.6.6.7.11.1-8)
    ArtifactHandleOnlyGuard,
    // Original 4 guards (§2.6.6.7.14.11)
    CacheKeyGuard,
    CacheMarker,
    CloudLeakageGuard,
    CompactionSchemaGuard,
    // Content-aware validation types [HSK-ACE-VAL-100]
    ContentClassification,
    ContentResolver,
    ContextDeterminismGuard,
    ContextPackFreshnessGuard,
    IndexDriftGuard,
    JobBoundaryRoutingGuard,
    LocalPayloadGuard,
    MemoryPromotionGuard,
    PromptInjectionGuard,
    ResolvedSnippet,
    RetrievalBudgetGuard,
    SecurityValidationResult,
    SecurityViolation,
    SecurityViolationType,
    SensitivityLevel,
    ValidatorPipeline,
};

// ============================================================================
// Tests
// ============================================================================
