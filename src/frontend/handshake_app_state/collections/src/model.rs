//! A saved view and its rows, in the words of the backend.

use serde::{Deserialize, Serialize};

/// The lane of blocks without a tag. The backend uses the same word.
pub const BLOCK_VIEW_UNTAGGED_LANE: &str = "__untagged__";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockViewKind {
    Table,
    Kanban,
    Calendar,
}

impl BlockViewKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BlockViewKind::Table => "table",
            BlockViewKind::Kanban => "kanban",
            BlockViewKind::Calendar => "calendar",
        }
    }

    pub fn parse_str(s: &str) -> Self {
        match s {
            "kanban" => BlockViewKind::Kanban,
            "calendar" => BlockViewKind::Calendar,
            _ => BlockViewKind::Table,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            BlockViewKind::Table => "Table",
            BlockViewKind::Kanban => "Kanban",
            BlockViewKind::Calendar => "Calendar",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
    pub fn as_str(self) -> &'static str {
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

    pub fn parse_str(s: &str) -> Option<Self> {
        Some(match s {
            "title" => BlockViewField::Title,
            "created" => BlockViewField::Created,
            "updated" => BlockViewField::Updated,
            "journal_date" => BlockViewField::JournalDate,
            "content_type" => BlockViewField::ContentType,
            "pinned" => BlockViewField::Pinned,
            "favorite" => BlockViewField::Favorite,
            "backlink_count" => BlockViewField::BacklinkCount,
            "mention_count" => BlockViewField::MentionCount,
            "tag_count" => BlockViewField::TagCount,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            BlockViewField::Title => "Title",
            BlockViewField::Created => "Created",
            BlockViewField::Updated => "Updated",
            BlockViewField::JournalDate => "Journal date",
            BlockViewField::ContentType => "Type",
            BlockViewField::Pinned => "Pinned",
            BlockViewField::Favorite => "Favorite",
            BlockViewField::BacklinkCount => "Backlinks",
            BlockViewField::MentionCount => "Mentions",
            BlockViewField::TagCount => "Tags",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockViewSortDirection {
    Asc,
    Desc,
}

impl BlockViewSortDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            BlockViewSortDirection::Asc => "asc",
            BlockViewSortDirection::Desc => "desc",
        }
    }

    pub fn indicator(self) -> &'static str {
        match self {
            BlockViewSortDirection::Asc => " ▲",
            BlockViewSortDirection::Desc => " ▼",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockViewSort {
    pub field: BlockViewField,
    pub direction: BlockViewSortDirection,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BlockViewQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tag_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mention_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BlockViewGroupBy {
    Tag,
    Field { field: BlockViewField },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockViewDefinition {
    pub kind: BlockViewKind,
    pub query: BlockViewQuery,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<BlockViewField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<BlockViewGroupBy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<BlockViewSort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar_date_field: Option<BlockViewField>,
}

impl BlockViewDefinition {
    pub fn of_kind(kind: BlockViewKind) -> Self {
        let group_by = match kind {
            BlockViewKind::Kanban => Some(BlockViewGroupBy::Tag),
            BlockViewKind::Table | BlockViewKind::Calendar => None,
        };
        Self {
            kind,
            query: BlockViewQuery::default(),
            columns: Vec::new(),
            group_by,
            sort: None,
            calendar_date_field: None,
        }
    }

    pub fn effective_columns(&self) -> Vec<BlockViewField> {
        if self.columns.is_empty() {
            vec![BlockViewField::Title, BlockViewField::Updated]
        } else {
            self.columns.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "SentRow")]
pub struct LoomBlockRow {
    pub block_id: String,
    pub title: Option<String>,
    pub original_filename: Option<String>,
    pub content_type: String,
    pub journal_date: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub pinned: bool,
    pub favorite: bool,
    pub backlink_count: i64,
    pub mention_count: i64,
    pub tag_count: i64,
}

impl LoomBlockRow {
    pub fn display_title(&self) -> &str {
        match &self.title {
            Some(t) if !t.trim().is_empty() => t.as_str(),
            _ => match &self.original_filename {
                Some(f) if !f.trim().is_empty() => f.as_str(),
                _ => self.block_id.as_str(),
            },
        }
    }

    pub fn cell_value(&self, field: BlockViewField) -> String {
        match field {
            BlockViewField::Title => self.display_title().to_owned(),
            BlockViewField::Created => self.created_at.clone(),
            BlockViewField::Updated => self.updated_at.clone(),
            BlockViewField::JournalDate => self.journal_date.clone().unwrap_or_default(),
            BlockViewField::ContentType => self.content_type.clone(),
            BlockViewField::Pinned => yes_no(self.pinned),
            BlockViewField::Favorite => yes_no(self.favorite),
            BlockViewField::BacklinkCount => self.backlink_count.to_string(),
            BlockViewField::MentionCount => self.mention_count.to_string(),
            BlockViewField::TagCount => self.tag_count.to_string(),
        }
    }
}

/// The form in which the backend sends a row.
#[derive(Deserialize)]
struct SentRow {
    block_id: String,
    title: Option<String>,
    original_filename: Option<String>,
    content_type: String,
    journal_date: Option<String>,
    created_at: String,
    updated_at: String,
    pinned: bool,
    favorite: bool,
    derived: Counts,
}

#[derive(Deserialize)]
struct Counts {
    backlink_count: i64,
    mention_count: i64,
    tag_count: i64,
}

impl From<SentRow> for LoomBlockRow {
    fn from(row: SentRow) -> Self {
        Self {
            block_id: row.block_id,
            title: row.title,
            original_filename: row.original_filename,
            content_type: row.content_type,
            journal_date: row.journal_date,
            created_at: row.created_at,
            updated_at: row.updated_at,
            pinned: row.pinned,
            favorite: row.favorite,
            backlink_count: row.derived.backlink_count,
            mention_count: row.derived.mention_count,
            tag_count: row.derived.tag_count,
        }
    }
}

fn yes_no(b: bool) -> String {
    if b {
        "yes".to_owned()
    } else {
        "no".to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BlockViewLane {
    pub key: String,
    pub blocks: Vec<LoomBlockRow>,
}

impl BlockViewLane {
    pub fn label(&self) -> &str {
        if self.key == BLOCK_VIEW_UNTAGGED_LANE {
            "Untagged"
        } else {
            self.key.as_str()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct BlockViewResults {
    pub blocks: Vec<LoomBlockRow>,
    /// Only for lanes.
    #[serde(default)]
    pub groups: Vec<BlockViewLane>,
    pub total_returned: u32,
}

/// Ascending first; the same column again turns the direction.
pub fn flip_direction(current: Option<BlockViewSort>, field: BlockViewField) -> BlockViewSort {
    let direction = match current {
        Some(sort) if sort.field == field && sort.direction == BlockViewSortDirection::Asc => {
            BlockViewSortDirection::Desc
        }
        // same field + desc, OR a different field, OR no current sort => asc
        _ => BlockViewSortDirection::Asc,
    };
    BlockViewSort { field, direction }
}

/// The day under which a calendar shows a block.
pub fn bucket_key(block: &LoomBlockRow, field: Option<BlockViewField>) -> String {
    match field {
        Some(BlockViewField::JournalDate) => block
            .journal_date
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "undated".to_owned()),
        Some(BlockViewField::Updated) => iso_date_slice(&block.updated_at),
        // created + default (and any other field) bucket by created_at, matching the React `default`.
        _ => iso_date_slice(&block.created_at),
    }
}

fn iso_date_slice(iso: &str) -> String {
    iso.chars().take(10).collect()
}

/// The tags to add and to remove when a card goes to another lane.
pub fn card_move_tags(from_key: &str, to_key: &str) -> (Vec<String>, Vec<String>) {
    let add_tags = if to_key == BLOCK_VIEW_UNTAGGED_LANE {
        Vec::new()
    } else {
        vec![to_key.to_owned()]
    };
    let remove_tags = if from_key == BLOCK_VIEW_UNTAGGED_LANE {
        Vec::new()
    } else {
        vec![from_key.to_owned()]
    };
    (add_tags, remove_tags)
}
