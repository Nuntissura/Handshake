//! The first save of a new note: where it stands, what it sends, its title and whether it holds text.

use std::collections::HashSet;

use serde_json::Value;

use handshake_rich_document_model::doc_json::{from_json_value, to_content_json_value};
use handshake_rich_document_model::node::{BlockNode, Child, NodeKind};
use handshake_rich_editor_export::export_plain_text;

/// Where the first save of a note without a document stands.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FirstSave {
    #[default]
    Idle,
    /// Asked for by a key, a button or a model; the shell sends it.
    Requested,
    Sending,
    /// What the person reads. The text is still in the note and the save can be asked for again.
    Failed(String),
}

impl FirstSave {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Requested | Self::Sending)
    }
}

/// What one first save sends, and what tells its document from older ones.
#[derive(Debug, Clone, PartialEq)]
pub struct FirstSaveContent {
    pub workspace_id: String,
    pub title: String,
    pub content_json: Value,
    /// The documents that were there before the first try.
    pub known_documents: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstSaveError {
    pub message: String,
    /// The server may have created the document all the same.
    pub outcome_unknown: bool,
    /// This try itself sent no create.
    pub created_nothing: bool,
}

const LONGEST_TITLE: usize = 120;

/// The title of a note that never got one: its first heading, else its first line that is not blank.
pub fn title_of(document: &BlockNode, untitled: &str) -> String {
    let blocks = || document.children.iter().filter_map(Child::as_block);
    let first_line = |block: &BlockNode| {
        export_plain_text(&BlockNode::doc(vec![block.clone()]))
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.chars().take(LONGEST_TITLE).collect::<String>().trim_end().to_owned())
    };
    blocks()
        .filter(|block| matches!(block.kind, NodeKind::Heading(_)))
        .find_map(first_line)
        .or_else(|| blocks().find_map(first_line))
        .unwrap_or_else(|| untitled.to_owned())
}

/// Whether the note holds anything that would be lost with it.
pub fn holds_text(document: &BlockNode) -> bool {
    document.children.iter().filter_map(Child::as_block).any(|block| {
        !matches!(block.kind, NodeKind::Paragraph | NodeKind::Heading(_))
            || block.children.iter().any(|child| match child {
                Child::Text(leaf) => leaf.text.to_string().chars().any(|character| !character.is_whitespace()),
                _ => true,
            })
    })
}

/// Whether two stored texts are the same document.
pub fn same_content(left: &Value, right: &Value) -> bool {
    match (from_json_value(left), from_json_value(right)) {
        (Ok(left), Ok(right)) => to_content_json_value(&left) == to_content_json_value(&right),
        _ => left == right,
    }
}

