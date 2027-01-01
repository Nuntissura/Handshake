//! Sends the first save of a new note.
//!
//! Creating has no idempotency key, so when the answer to a create got lost, the next try first looks whether
//! the document is there and takes that one over instead of making a second one.

use serde_json::Value;

use crate::backend::knowledge_documents::{
    CreateDocumentRequest, HskDocumentHeaders, KnowledgeDocumentsClient, KnowledgeDocumentsError,
};
pub use handshake_rich_editor_saving::first_save::{holds_text, FirstSave, FirstSaveContent, FirstSaveError};
use handshake_rich_editor_saving::first_save::same_content;

/// The title of a note that never got one.
pub fn title_of(document: &crate::rich_editor::document_model::node::BlockNode) -> String {
    handshake_rich_editor_saving::first_save::title_of(document, crate::tab_bar::UNTITLED_NOTE)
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
