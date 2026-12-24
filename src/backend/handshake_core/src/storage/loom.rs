use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoomArtifactBindingState {
    Reserved,
    Ready,
}

/// ArtifactStore location on the existing asset row; Asset/NewAsset remain unchanged.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoomArtifactBinding {
    pub asset_id: String,
    pub workspace_id: String,
    pub artifact_id: Uuid,
    pub state: LoomArtifactBindingState,
    pub retention_ttl_days: Option<u32>,
}

/// Publication proof constructed only after the Loom filesystem boundary verifies bytes.
#[derive(Clone, Debug)]
pub struct VerifiedLoomArtifact {
    pub(crate) asset: Asset,
    pub(crate) binding: LoomArtifactBinding,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Asset {
    pub asset_id: String,
    pub workspace_id: String,
    pub kind: String,
    pub mime: String,
    pub original_filename: Option<String>,
    pub content_hash: String,
    pub size_bytes: i64,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub classification: String,
    pub exportable: bool,
    pub is_proxy_of: Option<String>,
    pub proxy_asset_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct NewAsset {
    pub workspace_id: String,
    pub kind: String,
    pub mime: String,
    pub original_filename: Option<String>,
    pub content_hash: String,
    pub size_bytes: i64,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub classification: String,
    pub exportable: bool,
    pub is_proxy_of: Option<String>,
    pub proxy_asset_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoomBlockContentType {
    Note,
    File,
    AnnotatedFile,
    TagHub,
    Journal,
    /// MT-261 CanvasBoard: an Obsidian-canvas-class board. The board itself is a
    /// typed LoomBlock; placed items are block-id references (never copies).
    Canvas,
    /// MT-262 BlockCollectionViews: a saved block-collection view (table /
    /// Kanban / calendar). The view itself is a typed LoomBlock; its
    /// query/columns/grouping live in the dedicated `view_definition_json`
    /// column. Reads run through the real Loom query backend; mutations route
    /// through the normal block/edge update paths with receipts.
    ViewDef,
    /// WP-KERNEL-012 MT-046 (CKC): a CKC moodboard authored as a typed
    /// LoomBlock. Distinct from `Note` so the frontend native editor can resolve
    /// the moodboard surface directly instead of falling back to a note.
    CkcMoodboard,
    /// WP-KERNEL-012 MT-046 (CKC): a CKC character sheet authored as a typed
    /// LoomBlock. Distinct from `Note` so the frontend native editor can resolve
    /// the character surface directly instead of falling back to a note.
    CkcCharacter,
}

impl LoomBlockContentType {
    pub fn as_str(&self) -> &'static str {
        match self {
            LoomBlockContentType::Note => "note",
            LoomBlockContentType::File => "file",
            LoomBlockContentType::AnnotatedFile => "annotated_file",
            LoomBlockContentType::TagHub => "tag_hub",
            LoomBlockContentType::Journal => "journal",
            LoomBlockContentType::Canvas => "canvas",
            LoomBlockContentType::ViewDef => "view_def",
            LoomBlockContentType::CkcMoodboard => "ckc_moodboard",
            LoomBlockContentType::CkcCharacter => "ckc_character",
        }
    }
}

impl FromStr for LoomBlockContentType {
    type Err = crate::storage::StorageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "note" => Ok(LoomBlockContentType::Note),
            "file" => Ok(LoomBlockContentType::File),
            "annotated_file" => Ok(LoomBlockContentType::AnnotatedFile),
            "tag_hub" => Ok(LoomBlockContentType::TagHub),
            "journal" => Ok(LoomBlockContentType::Journal),
            "canvas" => Ok(LoomBlockContentType::Canvas),
            "view_def" => Ok(LoomBlockContentType::ViewDef),
            "ckc_moodboard" => Ok(LoomBlockContentType::CkcMoodboard),
            "ckc_character" => Ok(LoomBlockContentType::CkcCharacter),
            _ => Err(crate::storage::StorageError::Validation(
                "invalid loom block content_type",
            )),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreviewStatus {
    None,
    Pending,
    Generated,
    Failed,
}

impl PreviewStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            PreviewStatus::None => "none",
            PreviewStatus::Pending => "pending",
            PreviewStatus::Generated => "generated",
            PreviewStatus::Failed => "failed",
        }
    }
}

impl FromStr for PreviewStatus {
    type Err = crate::storage::StorageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "none" => Ok(PreviewStatus::None),
            "pending" => Ok(PreviewStatus::Pending),
            "generated" => Ok(PreviewStatus::Generated),
            "failed" => Ok(PreviewStatus::Failed),
            _ => Err(crate::storage::StorageError::Validation(
                "invalid loom preview status",
            )),
        }
    }
}

/// MT-259 GAP-LM-009: cache tier of a media asset's preview pyramid.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MediaTier {
    Thumb,
    Preview,
    Poster,
    Full,
}

impl MediaTier {
    pub fn as_str(&self) -> &'static str {
        match self {
            MediaTier::Thumb => "thumb",
            MediaTier::Preview => "preview",
            MediaTier::Poster => "poster",
            MediaTier::Full => "full",
        }
    }
}

impl FromStr for MediaTier {
    type Err = crate::storage::StorageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "thumb" => Ok(MediaTier::Thumb),
            "preview" => Ok(MediaTier::Preview),
            "poster" => Ok(MediaTier::Poster),
            "full" => Ok(MediaTier::Full),
            _ => Err(crate::storage::StorageError::Validation(
                "invalid media tier",
            )),
        }
    }
}

/// MT-259: status of one cache tier. `pending` = queued/regenerable, `ready` =
/// servable, `failed` = visible in the retry queue (never silent).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MediaTierStatus {
    Pending,
    Ready,
    Failed,
}

impl MediaTierStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            MediaTierStatus::Pending => "pending",
            MediaTierStatus::Ready => "ready",
            MediaTierStatus::Failed => "failed",
        }
    }
}

impl FromStr for MediaTierStatus {
    type Err = crate::storage::StorageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pending" => Ok(MediaTierStatus::Pending),
            "ready" => Ok(MediaTierStatus::Ready),
            "failed" => Ok(MediaTierStatus::Failed),
            _ => Err(crate::storage::StorageError::Validation(
                "invalid media tier status",
            )),
        }
    }
}

/// MT-259: a single cache-tier row for an asset's preview pyramid.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MediaAssetTier {
    pub tier_row_id: String,
    pub workspace_id: String,
    pub asset_id: String,
    pub tier: MediaTier,
    pub status: MediaTierStatus,
    pub tier_asset_id: Option<String>,
    pub content_hash: Option<String>,
    pub failure_reason: Option<String>,
    pub attempt_count: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// MT-259: upsert payload for a media tier (idempotent on (asset_id, tier)).
#[derive(Clone, Debug)]
pub struct MediaTierUpsert {
    pub workspace_id: String,
    pub asset_id: String,
    pub tier: MediaTier,
    pub status: MediaTierStatus,
    pub tier_asset_id: Option<String>,
    pub content_hash: Option<String>,
    pub failure_reason: Option<String>,
}

/// MT-259 GAP-LM-244a: a backend album/slideshow list-source.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomCollection {
    pub collection_id: String,
    pub workspace_id: String,
    pub title: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomCollectionMember {
    pub asset_id: String,
    pub position: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomCollectionWithMembers {
    pub collection: LoomCollection,
    pub members: Vec<LoomCollectionMember>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomBlockDerivedGeneratedBy {
    pub model: String,
    pub version: String,
    pub timestamp: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LoomBlockDerived {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_text_index: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_caption: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_score: Option<f64>,
    pub backlink_count: i64,
    pub mention_count: i64,
    pub tag_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_asset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_asset_id: Option<String>,
    pub preview_status: PreviewStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_by: Option<LoomBlockDerivedGeneratedBy>,
}

impl Default for LoomBlockDerived {
    fn default() -> Self {
        Self {
            full_text_index: None,
            embedding_id: None,
            auto_tags: None,
            auto_caption: None,
            quality_score: None,
            backlink_count: 0,
            mention_count: 0,
            tag_count: 0,
            thumbnail_asset_id: None,
            proxy_asset_id: None,
            preview_status: PreviewStatus::None,
            generated_by: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomBlock {
    pub block_id: String,
    pub workspace_id: String,
    pub content_type: LoomBlockContentType,
    pub document_id: Option<String>,
    pub asset_id: Option<String>,
    pub title: Option<String>,
    pub original_filename: Option<String>,
    pub content_hash: Option<String>,
    pub pinned: bool,
    pub favorite: bool,
    /// MT-183: user-controlled ordinal for the reorderable Pins grid. `None`
    /// (un-ordered) pins sort after explicitly-ordered pins, then by recency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_order: Option<i32>,
    pub journal_date: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub imported_at: Option<DateTime<Utc>>,
    pub derived: LoomBlockDerived,
}

/// Exact EventLedger identity returned by the durable mutation that created it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoomMutationEventReceipt {
    pub event_id: String,
    pub event_sequence: i64,
    pub created_at: DateTime<Utc>,
}

/// A Loom block mutation and the exact EventLedger row committed with it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomBlockMutationReceipt {
    pub block: LoomBlock,
    pub event: LoomMutationEventReceipt,
}

#[derive(Clone, Debug)]
pub struct NewLoomBlock {
    pub block_id: Option<String>,
    pub workspace_id: String,
    pub content_type: LoomBlockContentType,
    pub document_id: Option<String>,
    pub asset_id: Option<String>,
    pub title: Option<String>,
    pub original_filename: Option<String>,
    pub content_hash: Option<String>,
    pub pinned: bool,
    pub journal_date: Option<String>,
    pub imported_at: Option<DateTime<Utc>>,
    pub derived: LoomBlockDerived,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LoomBlockUpdate {
    pub title: Option<String>,
    pub pinned: Option<bool>,
    pub favorite: Option<bool>,
    pub journal_date: Option<String>,
    /// MT-183: set/clear the Pins-grid ordinal. Send a value to position the
    /// pin; send `null` via the dedicated reorder endpoint to clear it.
    #[serde(default)]
    pub pin_order: Option<i32>,
    /// Optional optimistic-concurrency token for interactive metadata edits. When present, the
    /// update succeeds only if the block still has this exact authority timestamp.
    #[serde(default)]
    pub expected_updated_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoomEdgeType {
    Mention,
    Tag,
    SubTag,
    Parent,
    AiSuggested,
}

impl LoomEdgeType {
    pub fn as_str(&self) -> &'static str {
        match self {
            LoomEdgeType::Mention => "mention",
            LoomEdgeType::Tag => "tag",
            LoomEdgeType::SubTag => "sub_tag",
            LoomEdgeType::Parent => "parent",
            LoomEdgeType::AiSuggested => "ai_suggested",
        }
    }
}

impl FromStr for LoomEdgeType {
    type Err = crate::storage::StorageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "mention" => Ok(LoomEdgeType::Mention),
            "tag" => Ok(LoomEdgeType::Tag),
            "sub_tag" => Ok(LoomEdgeType::SubTag),
            "parent" => Ok(LoomEdgeType::Parent),
            "ai_suggested" => Ok(LoomEdgeType::AiSuggested),
            _ => Err(crate::storage::StorageError::Validation(
                "invalid loom edge_type",
            )),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoomEdgeCreatedBy {
    User,
    Ai,
}

impl LoomEdgeCreatedBy {
    pub fn as_str(&self) -> &'static str {
        match self {
            LoomEdgeCreatedBy::User => "user",
            LoomEdgeCreatedBy::Ai => "ai",
        }
    }
}

impl FromStr for LoomEdgeCreatedBy {
    type Err = crate::storage::StorageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "user" => Ok(LoomEdgeCreatedBy::User),
            "ai" => Ok(LoomEdgeCreatedBy::Ai),
            _ => Err(crate::storage::StorageError::Validation(
                "invalid loom edge created_by",
            )),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomSourceAnchor {
    pub document_id: String,
    pub block_id: String,
    pub offset_start: i64,
    pub offset_end: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomEdge {
    pub edge_id: String,
    pub workspace_id: String,
    pub source_block_id: String,
    pub target_block_id: String,
    pub edge_type: LoomEdgeType,
    pub created_by: LoomEdgeCreatedBy,
    pub created_at: DateTime<Utc>,
    pub crdt_site_id: Option<String>,
    pub source_anchor: Option<LoomSourceAnchor>,
    /// MT-150: the exact `kernel_event_ledger` receipt (KNOWLEDGE_LOOM_TAG_MUTATED) committed
    /// atomically with this edge's creation. `None` only for edges projected by the
    /// rich-document backlink bridge, which writes them without a per-edge receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_ledger_event_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct NewLoomEdge {
    pub edge_id: Option<String>,
    pub workspace_id: String,
    pub source_block_id: String,
    pub target_block_id: String,
    pub edge_type: LoomEdgeType,
    pub created_by: LoomEdgeCreatedBy,
    pub crdt_site_id: Option<String>,
    pub source_anchor: Option<LoomSourceAnchor>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoomViewType {
    All,
    Unlinked,
    Sorted,
    Pins,
    Favorites,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LoomViewFilters {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<LoomBlockContentType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_from: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_to: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tag_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mention_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomViewGroup {
    pub edge_type: LoomEdgeType,
    pub target_block_id: String,
    pub blocks: Vec<LoomBlock>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "view_type", rename_all = "snake_case")]
pub enum LoomViewResponse {
    All { blocks: Vec<LoomBlock> },
    Unlinked { blocks: Vec<LoomBlock> },
    Pins { blocks: Vec<LoomBlock> },
    Favorites { blocks: Vec<LoomBlock> },
    Sorted { groups: Vec<LoomViewGroup> },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoomSearchSourceKind {
    LoomBlock,
    File,
    TagHub,
    Document,
    Symbol,
    WorkPacket,
    MicroTask,
    UserManualPage,
    WikiPage,
}

impl LoomSearchSourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LoomBlock => "loom_block",
            Self::File => "file",
            Self::TagHub => "tag_hub",
            Self::Document => "document",
            Self::Symbol => "symbol",
            Self::WorkPacket => "work_packet",
            Self::MicroTask => "micro_task",
            Self::UserManualPage => "user_manual_page",
            Self::WikiPage => "wiki_page",
        }
    }
}

impl FromStr for LoomSearchSourceKind {
    type Err = crate::storage::StorageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "loom_block" => Ok(Self::LoomBlock),
            "file" => Ok(Self::File),
            "tag_hub" => Ok(Self::TagHub),
            "document" => Ok(Self::Document),
            "symbol" => Ok(Self::Symbol),
            "work_packet" => Ok(Self::WorkPacket),
            "micro_task" => Ok(Self::MicroTask),
            "user_manual_page" => Ok(Self::UserManualPage),
            "wiki_page" => Ok(Self::WikiPage),
            _ => Err(crate::storage::StorageError::Validation(
                "invalid loom search source_kind",
            )),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LoomSearchFilters {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<LoomBlockContentType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tag_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mention_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backlink_depth: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_kinds: Vec<LoomSearchSourceKind>,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default)]
    pub whole_word: bool,
    #[serde(default)]
    pub is_regex: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomBlockSearchResult {
    pub block: LoomBlock,
    #[serde(default)]
    pub score: f64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoomSearchResultKind {
    LoomBlock,
    KnowledgeEntity,
    UserManualPage,
    WikiPage,
}

impl LoomSearchResultKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LoomBlock => "loom_block",
            Self::KnowledgeEntity => "knowledge_entity",
            Self::UserManualPage => "user_manual_page",
            Self::WikiPage => "wiki_page",
        }
    }
}

impl FromStr for LoomSearchResultKind {
    type Err = crate::storage::StorageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "loom_block" => Ok(Self::LoomBlock),
            "knowledge_entity" => Ok(Self::KnowledgeEntity),
            "user_manual_page" => Ok(Self::UserManualPage),
            "wiki_page" => Ok(Self::WikiPage),
            _ => Err(crate::storage::StorageError::Validation(
                "invalid loom search result_kind",
            )),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomGraphSearchResult {
    pub result_kind: LoomSearchResultKind,
    pub source_kind: LoomSearchSourceKind,
    pub ref_id: String,
    pub title: String,
    #[serde(default)]
    pub excerpt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<LoomBlock>,
    #[serde(default)]
    pub score: f64,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub metadata: serde_json::Value,
}

// =============================================================================
// LoomSearchV2 (WP-KERNEL-009 MT-264) — SurrealDB-native hybrid search over the
// derived loom_block_search_index projection.
// =============================================================================

/// A search query against the LoomSearchV2 hybrid index.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LoomSearchV2Request {
    /// The raw operator query text.
    pub query: String,
    /// Optional content_type facet filter (e.g. only 'note' blocks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<LoomBlockContentType>,
    /// Optional tag facet: only blocks tagged with one of these tag-hub block ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tag_ids: Vec<String>,
    /// When set, a REAL query embedding for the semantic (pgvector kNN) modality.
    /// `None` means no embedding model configured -> keyword/trigram only (the
    /// `semantic_available` flag on the response is false). NEVER fabricated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_embedding: Option<Vec<f32>>,
    /// Stable embedding-space id that produced `query_embedding`. Required for
    /// semantic scoring: vectors from different embedding spaces must never be
    /// compared. This is not the per-boot routing UUID; it is durable across
    /// restart for the same artifact hash and declared dimension.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_embedding_model: Option<String>,
    /// Graph blend: extra weight applied to a hit per inbound/outbound loom_edge
    /// (link-aware ranking). 0.0 disables the boost.
    #[serde(default)]
    pub graph_boost: f64,
    /// Max results.
    #[serde(default)]
    pub limit: u32,
    /// Result offset.
    #[serde(default)]
    pub offset: u32,
}

/// One hybrid search hit. Per-modality sub-scores are surfaced so the UI/tests
/// can prove which modality matched. `block` is a REFERENCE into loom_blocks
/// (open-in-place), never a content copy.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomSearchV2Hit {
    pub block: LoomBlock,
    /// Fused relevance score (keyword + trigram + vector + graph blend).
    pub score: f64,
    /// FTS ts_rank component.
    pub fts_rank: f64,
    /// pg_trgm similarity component.
    pub trgm_sim: f64,
    /// pgvector cosine similarity component (1 - cosine distance). 0.0 when the
    /// semantic modality is unavailable.
    pub vector_sim: f64,
    /// loom_edges degree used for the graph blend.
    pub edge_degree: i64,
    /// ts_headline highlight of the matching text (with <mark> markers).
    #[serde(default)]
    pub highlight: String,
}

/// The TYPED reason the semantic (pgvector) modality did not contribute to a
/// LoomSearchV2 result. When `semantic_available` is false this names WHY, so a
/// dropped semantic modality is never silent (WP-1 MT-014). `NoModel` is the
/// expected no-embedding-configured path; `DimMismatch` is a misconfiguration
/// (a model whose embedding dimensionality does not match the index) that
/// degrades to keyword/trigram instead of hard-erroring the query.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SemanticUnavailableReason {
    /// No embedding model configured (typed decline). Keyword/trigram only.
    NoModel,
    /// The configured model returned an embedding whose dimensionality does not
    /// match the index (`LOOM_SEARCH_EMBEDDING_DIM`). Degraded, not errored.
    DimMismatch { expected: usize, actual: usize },
}

/// A faceted, ranked LoomSearchV2 result set.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomSearchV2Response {
    pub hits: Vec<LoomSearchV2Hit>,
    /// content_type -> count facet over the (unpaginated) matching set.
    pub content_type_facets: std::collections::BTreeMap<String, i64>,
    /// Whether the semantic (pgvector) modality contributed (a query embedding
    /// was supplied). False => typed keyword/trigram fallback, no fabrication.
    pub semantic_available: bool,
    /// When `semantic_available` is false, the TYPED reason it was unavailable
    /// (WP-1 MT-014). `None` when the semantic modality WAS available, or when
    /// the storage layer produced the response without a degrade signal (the
    /// `loom_search` service layer sets it on a typed decline / dim mismatch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_unavailable_reason: Option<SemanticUnavailableReason>,
    /// Total matching hits before limit/offset.
    pub total: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuickSwitcherRecentInput {
    pub result_kind: LoomSearchResultKind,
    pub source_kind: LoomSearchSourceKind,
    pub ref_id: String,
    pub title: String,
    #[serde(default)]
    pub excerpt: String,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub metadata: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuickSwitcherRecent {
    pub workspace_id: String,
    pub hit_key: String,
    pub source_kind: LoomSearchSourceKind,
    pub ref_id: String,
    pub result_kind: LoomSearchResultKind,
    pub title: String,
    #[serde(default)]
    pub excerpt: String,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub metadata: serde_json::Value,
    pub selected_count: i64,
    pub selected_at: DateTime<Utc>,
    pub event_ledger_event_id: String,
}

// ---------------------------------------------------------------------------
// MT-191 LoomVisualDebugViews
//
// A bounded backend debug payload for no-context models and visual-debug
// surfaces. This is a projection over Loom authority rows (SurrealDB +
// EventLedger bridge evidence), never a parallel graph/search store and never a
// full-content export.
// ---------------------------------------------------------------------------

pub const LOOM_VISUAL_DEBUG_SCHEMA_ID: &str = "hsk.loom_visual_debug@1";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LoomVisualDebugCounts {
    pub blocks: i64,
    pub edges: i64,
    pub folders: i64,
    pub folder_members: i64,
    pub tag_hubs: i64,
    pub pinned_blocks: i64,
    pub favorite_blocks: i64,
    pub indexed_bridges: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomVisualDebugGraphNodeSummary {
    pub block_id: String,
    pub title: String,
    pub content_type: LoomBlockContentType,
    pub depth: u32,
    pub degree: u32,
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomVisualDebugGraphEdgeSummary {
    pub edge_id: String,
    pub source_block_id: String,
    pub target_block_id: String,
    pub edge_type: LoomEdgeType,
    pub stale: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomVisualDebugGraphState {
    pub scope: String,
    pub nodes: Vec<LoomVisualDebugGraphNodeSummary>,
    pub edges: Vec<LoomVisualDebugGraphEdgeSummary>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suppressed_hub_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomVisualDebugBacklinkSummary {
    pub edge_id: String,
    pub source_block_id: String,
    pub edge_type: LoomEdgeType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_snippet: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomVisualDebugBacklinkState {
    pub target_block_id: String,
    pub incoming: Vec<LoomVisualDebugBacklinkSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomVisualDebugFolderSummary {
    pub folder_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_folder_id: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub sort_mode: LoomFolderSortMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_ref: Option<String>,
    pub member_count: i64,
    pub sample_block_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomVisualDebugSearchHitSummary {
    pub result_kind: LoomSearchResultKind,
    pub source_kind: LoomSearchSourceKind,
    pub ref_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub excerpt: String,
    pub authority_table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieval_bias_schema_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieval_bias_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retrieval_bias_reasons: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomVisualDebugSearchState {
    pub query: String,
    pub result_count: usize,
    pub results: Vec<LoomVisualDebugSearchHitSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomVisualDebugSnapshot {
    pub workspace_id: String,
    pub schema_id: &'static str,
    pub authority_backend: LoomAuthorityBackend,
    pub authority_class: &'static str,
    pub start_block_id: String,
    pub route_ids: Vec<String>,
    pub counts: LoomVisualDebugCounts,
    pub graph: LoomVisualDebugGraphState,
    pub backlinks: LoomVisualDebugBacklinkState,
    pub folders: Vec<LoomVisualDebugFolderSummary>,
    pub search: LoomVisualDebugSearchState,
}

// ---------------------------------------------------------------------------
// MT-177 LoomBlockKnowledgeBridge
//
// The authority binding that makes the Loom surface resolve to the
// ProjectKnowledgeIndex (knowledge_entities) + EventLedger, rather than living
// as a parallel store. Per Master Spec §10.12 #9.1.1 (WP-KERNEL-009 authority
// supersession) the ONLY authority path is embedded SurrealDB + EventLedger; this is
// the positive binding for that rule.
// ---------------------------------------------------------------------------

/// The single authority backend for the Loom surface under WP-KERNEL-009.
///
/// There is intentionally only one variant. §10.12 #9.1.1 forbids any SQLite /
/// cache / offline / sidecar authority path for WP-009 Loom; the storage crate
/// compiles no `sqlite` module (see `storage/mod.rs`), so the single embedded
/// SurrealDB store is the only reachable backend and this enum makes that
/// explicit and assertable in tests.
///
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoomAuthorityBackend {
    /// The embedded store + EventLedger — the sole WP-009 Loom authority.
    SurrealEventLedger,
}

impl LoomAuthorityBackend {
    pub fn as_str(&self) -> &'static str {
        match self {
            LoomAuthorityBackend::SurrealEventLedger => "surreal_event_ledger",
        }
    }

    /// True iff this backend is a single-source-of-truth authority path (never
    /// a cache / offline / sidecar). Always true: the only variant is the
    /// embedded store + EventLedger authority.
    pub fn is_authority(&self) -> bool {
        matches!(self, LoomAuthorityBackend::SurrealEventLedger)
    }
}

/// The queryable, idempotent authority link between a `LoomBlock` and its
/// ProjectKnowledgeIndex entity (`knowledge_entities`, entity_kind=`loom_block`)
/// plus the EventLedger receipt that proves the bridge/index operation.
///
/// Backed by the `loom_block_knowledge_bridge` table (migration 0292).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoomKnowledgeBridge {
    /// The bridged LoomBlock (`loom_blocks.block_id`).
    pub block_id: String,
    pub workspace_id: String,
    /// The ProjectKnowledgeIndex authority handle
    /// (`knowledge_entities.entity_id`, KEN-...).
    pub entity_id: String,
    /// EventLedger receipt id (`kernel_event_ledger.event_id`) for the
    /// `KNOWLEDGE_LOOM_BLOCK_INDEXED` event.
    pub index_event_id: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

// ---------------------------------------------------------------------------
// MT-178 BacklinkComputation
//
// Master Spec §10.12 [LM-BACK-001..003] / Pattern H-5: every block surface
// shows the blocks referencing it (linked mentions) with a surrounding-text
// context snippet, PLUS unlinked mentions — text occurrences of a block's
// title/aliases that are NOT yet formal links, surfaced so one click converts
// them to edges (Obsidian unlinked-mentions idiom; feeds the Unlinked view).
// Authority is the embedded loom_edges + loom_blocks store (no parallel index).
// ---------------------------------------------------------------------------

/// A linked backlink: an incoming `LoomEdge` (MENTION/TAG/...) together with the
/// referencing source block and a surrounding-text context snippet.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomBacklink {
    /// The incoming edge whose `target_block_id` is the block being viewed.
    pub edge: LoomEdge,
    /// The block that references the viewed block (the edge source).
    pub source_block: LoomBlock,
    /// Surrounding-text snippet for the reference. `None` when the source block
    /// exposes no readable text (e.g. an asset-only file block with no title).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_snippet: Option<String>,
}

/// An unlinked mention: a block whose searchable text contains the viewed
/// block's title (or an alias) but which has NO formal MENTION/TAG edge to it.
/// One click converts it to a real edge.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomUnlinkedMention {
    /// The block that mentions the viewed block's title in plain text.
    pub source_block: LoomBlock,
    /// The matched term (the viewed block's title/alias).
    pub matched_term: String,
    /// A surrounding-text snippet showing the unlinked occurrence.
    pub snippet: String,
    /// Char offset of the match within the source block's scanned text.
    pub match_offset: i64,
}

/// Marker bounding a context snippet window (chars of surrounding context on
/// each side of a match). Kept small so backlink panels stay snappy and a
/// snippet never leaks an entire document.
pub const LOOM_SNIPPET_CONTEXT_CHARS: usize = 48;

// ---------------------------------------------------------------------------
// MT-179 LocalGraphApi + MT-180 GlobalGraphApi
//
// Master Spec §10.12 §9.4 (recursive CTE) / [LM-GRAPH-001] (local neighborhood
// with filters/edge-types/depth/stale-markers/source-citations) and §7.1.4.3 /
// [LM-GRAPH-002] (project global graph with performance limits + hub
// suppression). Authority = loom_edges + loom_blocks (+ the MT-177 bridge for
// citations). These are read projections over SurrealDB; never a parallel store.
// ---------------------------------------------------------------------------

/// A node in a Loom graph projection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomGraphNode {
    pub block: LoomBlock,
    /// BFS distance from the start block (0 = start). For the global graph this
    /// is 0 for every node (no single origin).
    pub depth: u32,
    /// Total number of edges (in + out) touching this node within the returned
    /// graph — used by the UI for sizing and by hub suppression.
    pub degree: u32,
    /// Stale marker: the node is NOT bridged to the ProjectKnowledgeIndex
    /// (no loom_block_knowledge_bridge row), i.e. it is not yet an indexed
    /// authority entity. A no-context reader can see un-indexed nodes at a
    /// glance (§10.12 stale markers).
    pub stale: bool,
    /// Source citation: the ProjectKnowledgeIndex entity id this node resolves
    /// to (`knowledge_entities.entity_id`), when bridged. `None` => stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
}

/// An edge in a Loom graph projection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomGraphEdge {
    pub edge: LoomEdge,
    /// Stale marker: the edge is an unconfirmed AI suggestion
    /// (`ai_suggested`, DerivedContent per [LM-EDGE-002]) — not user-authored
    /// authority until promoted.
    pub stale: bool,
}

/// A Loom graph projection (local neighborhood or global project graph).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomGraph {
    pub nodes: Vec<LoomGraphNode>,
    pub edges: Vec<LoomGraphEdge>,
    /// True when a performance limit clipped the result (more nodes/edges
    /// exist than were returned). The UI shows a "graph truncated" affordance.
    pub truncated: bool,
    /// Block ids suppressed as hubs (degree above the threshold) in the global
    /// graph. Empty for the local graph.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suppressed_hub_ids: Vec<String>,
}

/// Default node cap for the global graph (performance limit, [LM-GRAPH-002]).
pub const LOOM_GLOBAL_GRAPH_DEFAULT_NODE_LIMIT: u32 = 500;
/// Hard ceiling on the global-graph node cap.
pub const LOOM_GLOBAL_GRAPH_MAX_NODE_LIMIT: u32 = 5000;
/// Default degree above which a node is suppressed as a hub in the global graph.
pub const LOOM_GLOBAL_GRAPH_DEFAULT_HUB_DEGREE: u32 = 50;

// ---------------------------------------------------------------------------
// MT-182 TagsAndTagHubs
//
// Master Spec §10.12 [LM-TAG-001..005] / §7.1.4.3: a #tag is a first-class
// LoomBlock (content_type=tag_hub) carrying its own content, sub-tags (SUB_TAG
// edges) and backlinks ("even your tags are just notes"; closest external
// analog: Tana supertags). #tag edges are categorical; SUB_TAG models the
// nested-tag hierarchy (e.g. #project/alpha => SUB_TAG(child=alpha,
// parent=project)). Authority = loom_blocks + loom_edges.
// ---------------------------------------------------------------------------

/// A tag hub surface: the tag block itself plus its sub-tags (nested-tag
/// children), the blocks tagged with it, and its backlink count.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomTagHub {
    /// The tag_hub LoomBlock (its title is the tag name; it carries its own
    /// content like any note via its document_id).
    pub block: LoomBlock,
    /// Direct child tags: blocks that are the SOURCE of a SUB_TAG edge whose
    /// TARGET is this tag (the nested-tag hierarchy, [LM-TAG-003]).
    pub sub_tags: Vec<LoomBlock>,
    /// Blocks tagged with this tag: SOURCES of TAG edges whose TARGET is this
    /// tag. (Direct only; nested membership is exposed via list_blocks_for_tag
    /// with include_subtags.)
    pub tagged_blocks: Vec<LoomBlock>,
    /// Number of incoming edges (backlinks) to this tag hub.
    pub backlink_count: i64,
}

/// Build a surrounding-text snippet for a match located by `match_start`
/// (char index) and `match_len` (char length) within `text`. Returns a window
/// of up to `LOOM_SNIPPET_CONTEXT_CHARS` characters of context on each side,
/// with leading/trailing ellipses when the window is clipped. Operates on
/// Unicode scalar values (chars), never byte offsets, so multi-byte text is
/// never split mid-character.
pub fn loom_context_snippet(text: &str, match_start: usize, match_len: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() || match_start >= chars.len() {
        return text
            .trim()
            .chars()
            .take(LOOM_SNIPPET_CONTEXT_CHARS * 2)
            .collect();
    }
    let match_end = match_start.saturating_add(match_len).min(chars.len());
    let window_start = match_start.saturating_sub(LOOM_SNIPPET_CONTEXT_CHARS);
    let window_end = match_end
        .saturating_add(LOOM_SNIPPET_CONTEXT_CHARS)
        .min(chars.len());

    let mut snippet = String::new();
    if window_start > 0 {
        snippet.push_str("...");
    }
    let core: String = chars[window_start..window_end].iter().collect();
    snippet.push_str(core.trim());
    if window_end < chars.len() {
        snippet.push_str("...");
    }
    snippet
}

/// Find the first case-insensitive, word-boundary occurrence of `term` in
/// `text`, returning `(char_start, char_len)`. Word-boundary means the match is
/// not flanked by alphanumeric characters (so "plan" does not match "planning"
/// or "explanation"). Returns `None` when `term` is empty or absent.
///
/// This is the unlinked-mention detector: a plain-text occurrence of a block's
/// title that is a candidate for promotion to a formal edge.
pub fn loom_find_unlinked_term(text: &str, term: &str) -> Option<(usize, usize)> {
    let term_trimmed = term.trim();
    if term_trimmed.is_empty() {
        return None;
    }
    let hay: Vec<char> = text.chars().collect();
    let needle: Vec<char> = term_trimmed.to_lowercase().chars().collect();
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    let hay_lower: Vec<char> = hay.iter().flat_map(|c| c.to_lowercase()).collect();
    // to_lowercase can change length for some scripts; fall back to a simple
    // per-char lowercase comparison aligned to the original char vector to keep
    // offsets meaningful. Guard the rare expansion case by recomputing on the
    // original-length lowercase view.
    let hay_lc: Vec<char> = hay.iter().map(|c| c.to_ascii_lowercase()).collect();
    let scan: &Vec<char> = if hay_lc.len() == hay.len() {
        &hay_lc
    } else {
        &hay_lower
    };

    let is_word = |c: char| c.is_alphanumeric();
    let last_start = scan.len().saturating_sub(needle.len());
    for start in 0..=last_start {
        if scan[start..start + needle.len()] == needle[..] {
            let before_ok = start == 0 || !is_word(scan[start - 1]);
            let after_idx = start + needle.len();
            let after_ok = after_idx >= scan.len() || !is_word(scan[after_idx]);
            if before_ok && after_ok {
                return Some((start, needle.len()));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// MT-181 FolderTreeAndColorLabels
//
// Master Spec §7.1.4.3 / MT-181: a persistent Loom folder hierarchy with color
// labels, sort modes, and project membership ("links are the new folders" but
// an explicit tree is still offered). Authority = SurrealDB (loom_folders +
// loom_folder_members). An organizational overlay over LoomBlocks, never a
// second source of block truth.
// ---------------------------------------------------------------------------

/// Sort mode for a folder's contents.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoomFolderSortMode {
    NameAsc,
    NameDesc,
    CreatedDesc,
    UpdatedDesc,
    Manual,
}

impl LoomFolderSortMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            LoomFolderSortMode::NameAsc => "name_asc",
            LoomFolderSortMode::NameDesc => "name_desc",
            LoomFolderSortMode::CreatedDesc => "created_desc",
            LoomFolderSortMode::UpdatedDesc => "updated_desc",
            LoomFolderSortMode::Manual => "manual",
        }
    }
}

impl FromStr for LoomFolderSortMode {
    type Err = crate::storage::StorageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "name_asc" => Ok(LoomFolderSortMode::NameAsc),
            "name_desc" => Ok(LoomFolderSortMode::NameDesc),
            "created_desc" => Ok(LoomFolderSortMode::CreatedDesc),
            "updated_desc" => Ok(LoomFolderSortMode::UpdatedDesc),
            "manual" => Ok(LoomFolderSortMode::Manual),
            _ => Err(crate::storage::StorageError::Validation(
                "invalid loom folder sort_mode",
            )),
        }
    }
}

/// A Loom folder node (one row of `loom_folders`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoomFolder {
    pub folder_id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_folder_id: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub sort_mode: LoomFolderSortMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_order: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_ref: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Create payload for a Loom folder.
#[derive(Clone, Debug)]
pub struct NewLoomFolder {
    pub folder_id: Option<String>,
    pub workspace_id: String,
    pub parent_folder_id: Option<String>,
    pub name: String,
    pub color: Option<String>,
    pub sort_mode: LoomFolderSortMode,
    pub sort_order: Option<i32>,
    pub project_ref: Option<String>,
}

/// Preserve the three PATCH states for a field: absent -> `None`, explicit JSON null ->
/// `Some(None)`, and a value -> `Some(Some(value))`.
fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

/// Partial update for a Loom folder. `None` leaves a field unchanged; the
/// service-layer move/recolor endpoints decide which fields to send.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LoomFolderUpdate {
    #[serde(default)]
    pub name: Option<String>,
    /// Wrap to distinguish "set color" (Some(Some)) from "clear color"
    /// (Some(None)) from "leave unchanged" (None).
    #[serde(default)]
    pub color: Option<Option<String>>,
    #[serde(default)]
    pub sort_mode: Option<LoomFolderSortMode>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub sort_order: Option<Option<i32>>,
    /// Re-parent the folder (move within the tree). `Some(None)` makes it a
    /// root; `Some(Some(id))` nests it under `id` (cycle-checked).
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub parent_folder_id: Option<Option<String>>,
    #[serde(default)]
    pub project_ref: Option<Option<String>>,
}

// ---------------------------------------------------------------------------
// MT-184 WikiPageProjectionCompiler / MT-185 WikiPageEditableOverlay /
// MT-187 ObsidianImportBoundary
//
// Master Spec §10.12 §9.1.1: a wiki/topic page is a DisplayContent PROJECTION
// generated from LoomBlock authority, with citations (source block ids) and a
// staleness hash. It is NEVER authority: deleting a projection mutates no
// authority record, and a markdown vault / generated page MUST NOT become the
// source of truth (MT-187). Operator annotations live as their OWN authority
// rows alongside the regenerable projection (MT-185), so editing the overlay
// never promotes the projection to canonical.
//
// This rides on the existing knowledge_wiki_projections store (NEVER authority;
// no authority FK targets it) — no parallel projection infrastructure.
// ---------------------------------------------------------------------------

/// A compiled Loom wiki/topic page projection.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LoomWikiProjection {
    pub projection_id: String,
    pub workspace_id: String,
    pub title: String,
    /// Citations: the source LoomBlock ids this page was rendered from
    /// (block-as-unit-of-meaning provenance).
    pub source_block_ids: Vec<String>,
    /// The rendered wiki markdown (regenerable; never authority).
    pub rendered_content: String,
    /// sha256 over the source blocks' identity+content at render time. A
    /// mismatch against current authority marks the page stale.
    pub staleness_hash: String,
    /// `fresh` | `stale` | `rebuilding` | `failed`.
    pub rebuild_status: String,
    /// MT-241: typed compiled page kind
    /// (`module|concept|flow|entity|decision|index`); `None` for operator
    /// topic pages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_type: Option<String>,
    /// MT-242 (LM-PWIKI-006) compile stamp: EventLedger source version + the
    /// exact cited-source set (ids + content hashes) this page compiled from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile_stamp: Option<serde_json::Value>,
    /// Outbound wikilinks `[{"title", "projection_id"}]`.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub page_links: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// An operator annotation overlaid on a wiki projection (MT-185). Stored as its
/// OWN authority row so editing it never makes the projection canonical.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoomWikiOverlay {
    pub overlay_id: String,
    pub projection_id: String,
    pub workspace_id: String,
    /// The operator's annotation text (authority — this IS canonical, unlike
    /// the projection it annotates).
    pub annotation: String,
    /// Optional anchor into the projection (e.g. a source block id the note is
    /// about); free-form, never an absolute path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

// ---------------------------------------------------------------------------
// MT-188 NavigationBreadcrumbs
//
// Master Spec MT-188: a breadcrumb trail across the entity spine (project /
// folder / doc / block / symbol / WP / MT / source span) so any block is
// locatable. Borrows the VS Code / Obsidian breadcrumb idiom but over Handshake
// entities. Reuses the MT-181 folder tree + the MT-177 ProjectKnowledgeIndex
// bridge; a read projection, never a parallel store.
// ---------------------------------------------------------------------------

/// A single crumb in a navigation breadcrumb trail.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoomBreadcrumb {
    /// The crumb kind: `workspace` | `project` | `folder` | `block` | `entity`.
    pub kind: String,
    /// A stable id for the crumb target (workspace id, folder id, block id,
    /// knowledge entity id, or a project ref token). Never an absolute path.
    pub id: String,
    /// Human-readable label (folder/block title, etc.).
    pub label: String,
}

/// The breadcrumb trail for a LoomBlock: root-first crumbs spanning the entity
/// spine down to the block (and its ProjectKnowledgeIndex entity).
///
/// A block can live in multiple folders; `folder_path` is the trail of ONE
/// chosen folder branch (the first by deterministic order) when present.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomBreadcrumbTrail {
    pub block_id: String,
    pub crumbs: Vec<LoomBreadcrumb>,
}

/// The result of importing a markdown-like note into Loom authority (MT-187):
/// the created authority LoomBlock + the backing RichDocument id, plus any
/// import warnings (unsupported features). The markdown source is never stored
/// as authority — only these durable authority records.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomMarkdownImport {
    /// The new authority LoomBlock (content_type=note), bridged to the
    /// ProjectKnowledgeIndex.
    pub block: LoomBlock,
    /// The backing RichDocument authority record id (KRD-...).
    pub rich_document_id: String,
    /// Import warnings (e.g. unsupported markdown features), human-readable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// One atomic Stage provenance card request. Unlike the generic Canvas card
/// route, this operation owns its cross-process idempotency key and must commit
/// the RichDocument/Loom projection and Canvas placement in one transaction.
pub const LOOM_CANVAS_STAGE_PROVENANCE_SCHEMA: &str = "handshake.canvas-stage-capture-ref.v1";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoomCanvasStageProvenance {
    pub schema_id: String,
    pub artifact_id: String,
    pub sha256: String,
    pub manifest_ref: String,
    pub causal_action_id: String,
}

#[derive(Clone, Debug)]
pub struct NewLoomCanvasStageCard {
    pub canvas_block_id: String,
    pub workspace_id: String,
    pub title: String,
    pub markdown: String,
    pub stage_provenance_key: String,
    pub stage_provenance: LoomCanvasStageProvenance,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub z_index: i32,
}

#[derive(Clone, Debug)]
pub struct LoomCanvasStageCard {
    pub block: LoomBlock,
    pub rich_document_id: String,
    pub placement: LoomCanvasPlacement,
    /// True only for the transaction that inserted this authority. A caller
    /// released from the advisory lock onto the pre-existing tuple receives
    /// false and must not compensate/delete another caller's placement.
    pub created_by_request: bool,
}

/// Exact ownership receipt required to compensate a Stage-created Canvas card.
/// Every identity is supplied by the successful create response/request and is
/// re-verified under the create operation's advisory-lock domain before delete.
#[derive(Clone, Debug)]
pub struct CompensateLoomCanvasStageCard {
    pub canvas_block_id: String,
    pub workspace_id: String,
    pub placement_id: String,
    pub placed_block_id: String,
    pub stage_provenance_key: String,
    pub stage_provenance: LoomCanvasStageProvenance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoomCanvasStageCompensation {
    /// True when this call removed the complete owned tuple. False means a
    /// previous identical call already committed and every owned row is absent.
    pub removed_by_request: bool,
}

// ---------------------------------------------------------------------------
// MT-261 CanvasBoard (Loom canvas-class)
//
// Master Spec §7.1.4.3 / §10.12: an Obsidian-canvas-class surface over LoomBlock
// authority. The board IS a typed `LoomBlock(content_type=canvas)`; placed items
// are block-id REFERENCES (FK, never content copies); semantic edges are real
// `loom_edges` (via create_loom_edge); visual-only edges are board-local
// decoration that is EXPLICITLY NOT graph authority. Board state (viewport) is
// a typed object value on the SurrealDB canvas row.
// Authority = SurrealDB + EventLedger; the React canvas is a projection only.
//
// TRAP GUARD: this is the NEW LoomBoard, NOT the legacy Excalidraw sketch canvas
// (`canvas_nodes`/`canvas_edges`, migration 0005), which stores content COPIES.
// ---------------------------------------------------------------------------

/// The board-state (viewport) object-value schema id for `loom_canvas_boards`.
pub const LOOM_CANVAS_BOARD_SCHEMA_ID: &str = "hsk.loom_canvas_board@1";

/// A canvas board: the typed LoomBlock plus its viewport state and the
/// EventLedger receipt for the last board-state write.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LoomCanvasBoard {
    /// The canvas LoomBlock id (content_type=`canvas`). Board row PK == block_id.
    pub block_id: String,
    pub workspace_id: String,
    /// Viewport / board-level SurrealDB object value
    /// (`{schema_id, pan_x, pan_y, zoom}`).
    pub board_state: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub event_ledger_event_id: String,
}

/// A placement: a block-id REFERENCE positioned on a canvas. Never a content
/// copy — the referenced block's content is read live through `placed_block_id`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LoomCanvasPlacement {
    pub placement_id: String,
    pub canvas_block_id: String,
    pub workspace_id: String,
    /// FK to `loom_blocks.block_id` — the live source of truth (not a copy).
    pub placed_block_id: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub z_index: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// WP-KERNEL-012 MT-080 FIX A (CARD-ORIGIN): true when this placement was
    /// created by the inline text-card editor (`create_canvas_card`), so the
    /// frontend can restore an inline-editable text card across sessions. Generic
    /// block references are false. Defaults false for pre-migration payloads.
    #[serde(default)]
    pub is_text_card: bool,
    /// MT-033: the Atelier items this card stands for, each `"{refKind}:{item_id}"`. Several when
    /// intake items hold the same bytes and therefore share one block.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub atelier_refs: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Exact receipt for creating one Canvas placement without copying its source block.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LoomCanvasPlacementCreateReceipt {
    pub placement: LoomCanvasPlacement,
    pub event: LoomMutationEventReceipt,
}

/// Exact receipt for deleting one Canvas placement while preserving its source block.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoomCanvasPlacementRemovalReceipt {
    pub workspace_id: String,
    pub canvas_block_id: String,
    pub placement_id: String,
    pub placed_block_id: String,
    pub event: LoomMutationEventReceipt,
}

/// Create payload for a placement (reference, never a copy).
#[derive(Clone, Debug)]
pub struct NewLoomCanvasPlacement {
    pub canvas_block_id: String,
    pub workspace_id: String,
    pub placed_block_id: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub z_index: i32,
    pub group_id: Option<String>,
    /// True only for the inline text-card path (`create_canvas_card`); generic
    /// block placement leaves this false.
    pub is_text_card: bool,
    /// Canonical SHA-256 key for an idempotent Stage capture provenance tuple.
    /// `None` for every ordinary Canvas placement. The store enforces at most
    /// one non-null key per workspace and canvas.
    pub stage_provenance_key: Option<String>,
    /// MT-033: see [`LoomCanvasPlacement::atelier_refs`].
    pub atelier_refs: Vec<String>,
}

/// Partial update for a placement (move / resize / group). `None` leaves a field
/// unchanged.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LoomCanvasPlacementUpdate {
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
    #[serde(default)]
    pub w: Option<f64>,
    #[serde(default)]
    pub h: Option<f64>,
    #[serde(default)]
    pub z_index: Option<i32>,
    /// `Some(Some(id))` sets a group; `Some(None)` clears it; `None` leaves it.
    #[serde(default)]
    pub group_id: Option<Option<String>>,
    /// MT-033: Atelier items to add to the card's. The store unites them, so two additions at once
    /// keep both.
    #[serde(default)]
    pub add_atelier_refs: Option<Vec<String>>,
}

/// A visual-only edge between two placements. EXPLICITLY NOT graph authority: it
/// never becomes a `loom_edge` and never appears in the Loom graph.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LoomCanvasVisualEdge {
    pub visual_edge_id: String,
    pub canvas_block_id: String,
    pub workspace_id: String,
    pub from_placement_id: String,
    pub to_placement_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// The full canvas projection: board + placements + visual-only edges. Semantic
/// edges are NOT included here — they live in the Loom graph (loom_edges) and
/// are fetched through the existing graph APIs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoomCanvasBoardView {
    pub board: LoomCanvasBoard,
    pub placements: Vec<LoomCanvasPlacement>,
    pub visual_edges: Vec<LoomCanvasVisualEdge>,
}

// =============================================================================
// MT-262 BlockCollectionViews
// =============================================================================

/// The shape a saved block-collection view renders as. Each kind reads the SAME
/// real Loom query backend; only the projection differs.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BlockViewKind {
    Table,
    Kanban,
    Calendar,
}

impl BlockViewKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            BlockViewKind::Table => "table",
            BlockViewKind::Kanban => "kanban",
            BlockViewKind::Calendar => "calendar",
        }
    }
}

impl FromStr for BlockViewKind {
    type Err = crate::storage::StorageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "table" => Ok(BlockViewKind::Table),
            "kanban" => Ok(BlockViewKind::Kanban),
            "calendar" => Ok(BlockViewKind::Calendar),
            _ => Err(crate::storage::StorageError::Validation(
                "invalid block view kind",
            )),
        }
    }
}

/// A typed, sortable column / field projected from a real block field. Every
/// variant maps to a concrete SQL column so ORDER BY runs server-side (never a
/// client-side sort over a partial page).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BlockViewField {
    Title,
    Created,
    Updated,
    JournalDate,
    ContentType,
    Pinned,
    Favorite,
    BacklinkCount,
    MentionCount,
    TagCount,
}

impl BlockViewField {
    /// The fully-qualified, injection-safe SQL column this field orders by.
    /// Returned as a `&'static str` so it is impossible to inject operator
    /// text into ORDER BY.
    pub fn order_column(&self) -> &'static str {
        match self {
            BlockViewField::Title => "b.title",
            BlockViewField::Created => "b.created_at",
            BlockViewField::Updated => "b.updated_at",
            BlockViewField::JournalDate => "b.journal_date",
            BlockViewField::ContentType => "b.content_type",
            BlockViewField::Pinned => "b.pinned",
            BlockViewField::Favorite => "b.favorite",
            BlockViewField::BacklinkCount => "b.backlink_count",
            BlockViewField::MentionCount => "b.mention_count",
            BlockViewField::TagCount => "b.tag_count",
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            BlockViewField::Title => "title",
            BlockViewField::Created => "created",
            BlockViewField::Updated => "updated",
            BlockViewField::JournalDate => "journal_date",
            BlockViewField::ContentType => "content_type",
            BlockViewField::Pinned => "pinned",
            BlockViewField::Favorite => "favorite",
            BlockViewField::BacklinkCount => "backlink_count",
            BlockViewField::MentionCount => "mention_count",
            BlockViewField::TagCount => "tag_count",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BlockViewSortDirection {
    Asc,
    #[default]
    Desc,
}

impl BlockViewSortDirection {
    /// SQL keyword — `&'static str`, never operator text.
    pub fn sql(&self) -> &'static str {
        match self {
            BlockViewSortDirection::Asc => "ASC",
            BlockViewSortDirection::Desc => "DESC",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlockViewSort {
    pub field: BlockViewField,
    #[serde(default)]
    pub direction: BlockViewSortDirection,
}

/// The query a saved view runs. Maps 1:1 to the existing `LoomViewFilters`
/// (server-side SQL filtering). `tag_ids` doubles as the Kanban grouping
/// universe when the view groups by tag.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BlockViewQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<LoomBlockContentType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_from: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_to: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tag_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mention_ids: Vec<String>,
}

impl BlockViewQuery {
    pub fn to_filters(&self) -> LoomViewFilters {
        LoomViewFilters {
            content_type: self.content_type.clone(),
            mime: self.mime.clone(),
            date_from: self.date_from,
            date_to: self.date_to,
            tag_ids: self.tag_ids.clone(),
            mention_ids: self.mention_ids.clone(),
        }
    }
}

/// How a Kanban view groups its cards. Tag-edge grouping is the drag target
/// (drag = real tag edge create/delete); field grouping buckets by a typed
/// block field.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BlockViewGroupBy {
    /// Group by tag edge: one lane per tag block id (plus an implicit
    /// "untagged" lane). Drag between lanes mutates the real tag edges.
    Tag,
    /// Group by a typed block field (e.g. content_type).
    Field { field: BlockViewField },
}

/// The full definition of a saved view, persisted in `view_definition_json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlockViewDefinition {
    pub kind: BlockViewKind,
    #[serde(default)]
    pub query: BlockViewQuery,
    /// Columns shown in the table view (typed fields, ordered).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<BlockViewField>,
    /// Kanban grouping (only meaningful for `kind = kanban`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<BlockViewGroupBy>,
    /// Server-side sort (table / calendar ordering).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<BlockViewSort>,
    /// Which date field the calendar view buckets by (defaults to created).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar_date_field: Option<BlockViewField>,
}

/// A saved view block: the typed LoomBlock plus its decoded definition.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlockViewRecord {
    pub block: LoomBlock,
    pub definition: BlockViewDefinition,
    /// Exact transactional-outbox event created by the mutation. This is
    /// service-layer coordination state and is never part of the public JSON.
    #[serde(skip)]
    pub publication_event_id: Option<Uuid>,
}

/// Result of executing a saved view's query against the real Loom backend.
/// `blocks` is the flat (table/calendar) result; `groups` is populated for
/// Kanban views (one entry per lane, in stable order).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlockViewResults {
    pub kind: BlockViewKind,
    pub blocks: Vec<LoomBlock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<BlockViewLane>,
    pub total_returned: u32,
}

/// One Kanban lane: a grouping key (tag block id, field value, or "untagged")
/// plus the blocks in that lane (already server-side sorted).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlockViewLane {
    /// Stable lane key. For tag grouping this is the tag block id (or the
    /// sentinel `__untagged__`); for field grouping it is the field value.
    pub key: String,
    pub blocks: Vec<LoomBlock>,
}

/// The sentinel lane key for blocks with no tag in a tag-grouped Kanban view.
pub const BLOCK_VIEW_UNTAGGED_LANE: &str = "__untagged__";

#[cfg(test)]
mod mt178_helper_tests {
    use super::*;

    #[test]
    fn snippet_windows_around_match_with_ellipses() {
        let text = "The quick brown fox jumps over the lazy dog and keeps running far away here";
        // match "fox" (start char 16, len 3)
        let start = text.find("fox").map(|b| text[..b].chars().count()).unwrap();
        let snip = loom_context_snippet(text, start, 3);
        assert!(snip.contains("fox"), "snippet keeps the match: {snip}");
        // short text on the left -> no leading ellipsis; long tail -> trailing ellipsis
        assert!(snip.starts_with("The"), "left context not clipped: {snip}");
        assert!(snip.ends_with("..."), "right context clipped: {snip}");
    }

    #[test]
    fn snippet_handles_match_at_start_and_short_text() {
        let snip = loom_context_snippet("hello world", 0, 5);
        assert_eq!(snip, "hello world");
        assert!(!snip.starts_with("..."));
        assert!(!snip.ends_with("..."));
    }

    #[test]
    fn snippet_never_splits_multibyte_chars() {
        let text = "café au lait résumé naïve façade";
        let start = text.chars().position(|c| c == 'r').unwrap();
        let snip = loom_context_snippet(text, start, 6);
        // valid UTF-8 string out (no panic, accents preserved)
        assert!(snip.contains("résumé"), "multibyte preserved: {snip}");
    }

    #[test]
    fn unlinked_term_matches_on_word_boundary_only() {
        // exact word match
        assert!(loom_find_unlinked_term("see the Roadmap today", "Roadmap").is_some());
        // case-insensitive
        assert!(loom_find_unlinked_term("the ROADMAP is set", "roadmap").is_some());
        // NOT a substring of a larger word
        assert!(loom_find_unlinked_term("planning is hard", "plan").is_none());
        assert!(loom_find_unlinked_term("the explanation", "plan").is_none());
        // empty term never matches
        assert!(loom_find_unlinked_term("anything", "").is_none());
        assert!(loom_find_unlinked_term("anything", "   ").is_none());
    }

    #[test]
    fn unlinked_term_returns_char_offset() {
        let text = "alpha beta gamma";
        let (start, len) = loom_find_unlinked_term(text, "beta").expect("match");
        assert_eq!(start, 6);
        assert_eq!(len, 4);
    }
}

/// WP-KERNEL-012 MT-046 (CKC): the two new CKC LoomBlock content types plus the
/// migration that widens the DB CHECK constraint. Pure unit tests (no DB).
#[cfg(test)]
mod mt046_ckc_content_type_tests {
    use super::LoomBlockContentType;
    use std::str::FromStr;

    #[test]
    fn ckc_content_types_round_trip_as_str_and_from_str() {
        for ty in [
            LoomBlockContentType::CkcMoodboard,
            LoomBlockContentType::CkcCharacter,
        ] {
            let s = ty.as_str();
            let parsed = LoomBlockContentType::from_str(s).expect("from_str parses as_str");
            assert_eq!(parsed, ty, "round-trip failed for {s}");
        }
        assert_eq!(LoomBlockContentType::CkcMoodboard.as_str(), "ckc_moodboard");
        assert_eq!(LoomBlockContentType::CkcCharacter.as_str(), "ckc_character");
    }

    #[test]
    fn ckc_content_types_serde_uses_snake_case() {
        // The wire form (serde rename_all="snake_case") must match as_str so the
        // frontend and the DB CHECK constraint agree on the literal.
        let json = serde_json::to_string(&LoomBlockContentType::CkcMoodboard).unwrap();
        assert_eq!(json, "\"ckc_moodboard\"");
        let json = serde_json::to_string(&LoomBlockContentType::CkcCharacter).unwrap();
        assert_eq!(json, "\"ckc_character\"");
    }

    #[test]
    fn unknown_content_type_still_rejected() {
        assert!(LoomBlockContentType::from_str("not_a_type").is_err());
    }

    #[test]
    fn declarative_schema_allows_ckc_content_types() {
        let schema = include_str!("surreal/schema.surql");
        let content_type = "DEFINE FIELD OVERWRITE content_type ON TABLE loom_blocks TYPE 'note' | 'file' | 'annotated_file' | 'tag_hub' | 'journal' | 'canvas' | 'view_def' | 'ckc_moodboard' | 'ckc_character';";
        assert!(schema.lines().any(|line| line == content_type));
    }
}
