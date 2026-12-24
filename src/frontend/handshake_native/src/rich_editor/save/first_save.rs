//! The first save of a new note.
//!
//! A new note has no document on the server until it is saved for the first time. Only then the document is
//! created, with the title the text gives it. Creating has no idempotency key, so when the answer to a create
//! got lost, the next try first looks whether the document is there and takes that one over instead of making
//! a second one.

use std::collections::HashSet;

use serde_json::Value;

use crate::backend::knowledge_documents::{
    CreateDocumentRequest, HskDocumentHeaders, KnowledgeDocumentsClient, KnowledgeDocumentsError,
};
use crate::rich_editor::document_model::doc_json::{from_json_value, to_content_json_value};
use crate::rich_editor::document_model::node::{BlockNode, Child, NodeKind};
use crate::rich_editor::save::export::export_plain_text;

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
pub fn title_of(document: &BlockNode) -> String {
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
        .unwrap_or_else(|| crate::tab_bar::UNTITLED_NOTE.to_owned())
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

fn same_content(left: &Value, right: &Value) -> bool {
    match (from_json_value(left), from_json_value(right)) {
        (Ok(left), Ok(right)) => to_content_json_value(&left) == to_content_json_value(&right),
        _ => left == right,
    }
}

fn refused(why: &str) -> FirstSaveError {
    FirstSaveError {
        message: format!("This note is not saved: {why} The text is still here; you can save it again."),
        outcome_unknown: false,
        created_nothing: false,
    }
}

fn error_of(error: &KnowledgeDocumentsError) -> FirstSaveError {
    use KnowledgeDocumentsError as E;
    match error {
        E::UnexpectedStatus { status: 401, .. } => refused("you are not logged in."),
        E::Forbidden(reason) => refused(&format!("the server did not allow it ({reason}).")),
        E::BadRequest(reason) => refused(&format!("the server did not accept it ({reason}).")),
        E::UnexpectedStatus { status, .. } if (400..500).contains(status) && *status != 408 => {
            refused(&format!("the server refused it (status {status})."))
        }
        E::Server(_) | E::Transport(_) | E::Parse(_) | E::UnexpectedStatus { .. } => FirstSaveError {
            message: "The server gave no usable answer, so it is not known whether this note was saved. \
                      The text is still here. Save it again: the server is asked first, so there will not \
                      be two notes."
                .to_owned(),
            outcome_unknown: true,
            created_nothing: false,
        },
        other => refused(&format!("{other}.")),
    }
}

/// The document an earlier try left on the server, if there is one.
async fn find_created(
    client: &KnowledgeDocumentsClient,
    headers: &HskDocumentHeaders,
    content: &FirstSaveContent,
) -> Result<Option<Value>, KnowledgeDocumentsError> {
    let listed = client.list_documents(headers, &content.workspace_id).await?;
    for summary in listed.into_iter().filter(|summary| {
        summary.title == content.title && !content.known_documents.contains(&summary.rich_document_id)
    }) {
        let document = client.load_document(headers, &summary.rich_document_id).await?.document;
        if document.get("content_json").is_some_and(|stored| same_content(stored, &content.content_json)) {
            return Ok(Some(document));
        }
    }
    Ok(None)
}

/// Create the document of a new note and return it as the server stored it. `earlier` is what a try whose
/// outcome is unknown sent: its document is looked for first, and `true` says that it was found.
pub async fn create(
    client: KnowledgeDocumentsClient,
    headers: HskDocumentHeaders,
    signed_in: bool,
    content: FirstSaveContent,
    earlier: Option<FirstSaveContent>,
) -> Result<(Value, bool), FirstSaveError> {
    // Until the earlier try is answered, its outcome stays open whatever happens to this one.
    let still_open = |error: FirstSaveError| FirstSaveError {
        outcome_unknown: earlier.is_some(),
        created_nothing: true,
        ..error
    };
    if !signed_in {
        return Err(still_open(refused("you are not logged in.")));
    }
    if let Some(earlier) = &earlier {
        match find_created(&client, &headers, earlier).await {
            Ok(Some(document)) => return Ok((document, true)),
            Ok(None) => {}
            Err(error) => return Err(still_open(error_of(&error))),
        }
    }
    let request = CreateDocumentRequest {
        workspace_id: content.workspace_id,
        title: content.title,
        create_if_title_absent: false,
        content_json: Some(content.content_json),
        schema_version: None,
        project_ref: None,
        folder_ref: None,
    };
    match client.create_document(&headers, &request).await {
        Ok(response) => Ok((response.document, false)),
        Err(error) => Err(error_of(&error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_is_the_first_heading_then_the_first_line_then_untitled() {
        let note = |blocks| title_of(&BlockNode::doc(blocks));
        assert_eq!(
            note(vec![BlockNode::paragraph("intro"), BlockNode::heading(2, " Plan "), BlockNode::heading(1, "Later")]),
            "Plan"
        );
        assert_eq!(note(vec![BlockNode::paragraph("  "), BlockNode::paragraph("milk")]), "milk");
        assert_eq!(note(vec![BlockNode::paragraph("")]), crate::tab_bar::UNTITLED_NOTE);
    }
}
