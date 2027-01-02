//! The open documents as the host last gave them, and the addresses by which servers name them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use handshake_code_editor_panels_model::{normalized_path_key, path_from_lsp_uri};
use lsp_types::{DocumentChangeOperation, DocumentChanges, ResourceOp, Url, WorkspaceEdit};

use crate::connection::lock;

#[derive(Debug, Clone)]
pub(crate) struct Document {
    pub uri: Arc<str>,
    pub language_id: Arc<str>,
    pub version: i64,
    pub text: Arc<str>,
    /// Counts the calls of the host; a later one has a higher number.
    pub generation: u64,
}

#[derive(Default)]
pub(crate) struct Documents(Mutex<HashMap<String, Entry>>);

#[derive(Default)]
struct Entry {
    /// The newest call about this document, also when that closed it.
    generation: u64,
    open: Option<Document>,
}

/// One key for all spellings of an address: servers write drive letters and colons in their own way.
fn key(uri: &str) -> String {
    let path = Url::parse(uri).ok().as_ref().and_then(path_from_lsp_uri);
    path.map_or_else(|| uri.to_owned(), |path| normalized_path_key(&path))
}

impl Documents {
    /// False when a later call about this document came first.
    pub(crate) fn put(&self, document: Document) -> bool {
        let mut all = lock(&self.0);
        let entry = all.entry(key(&document.uri)).or_default();
        if document.generation <= entry.generation {
            return false;
        }
        entry.generation = document.generation;
        entry.open = Some(document);
        true
    }

    pub(crate) fn close(&self, uri: &str, generation: u64) -> bool {
        let mut all = lock(&self.0);
        let entry = all.entry(key(uri)).or_default();
        if generation <= entry.generation {
            return false;
        }
        entry.generation = generation;
        entry.open = None;
        true
    }

    pub(crate) fn get(&self, uri: &str) -> Option<Document> {
        lock(&self.0).get(&key(uri))?.open.clone()
    }

    /// The address as the host writes it.
    pub(crate) fn spelling(&self, uri: &Url) -> Url {
        let known = self.get(uri.as_str());
        known.and_then(|document| Url::parse(&document.uri).ok()).unwrap_or_else(|| uri.clone())
    }

    /// Checks an edit before anybody sees it: with the addresses of the host, and the versions of the open documents.
    pub(crate) fn check_edit(
        &self,
        mut edit: WorkspaceEdit,
        changes_files: bool,
    ) -> Result<(WorkspaceEdit, Vec<(String, i64)>), EditProblem> {
        let mut versions = Vec::new();
        let mut see = |uri: &mut Url, made_for: Option<i32>| {
            *uri = self.spelling(uri);
            let Some(document) = self.get(uri.as_str()) else { return Ok(()) };
            if made_for.is_some_and(|version| i64::from(version) != document.version) {
                return Err(EditProblem::Outdated);
            }
            versions.push((uri.to_string(), document.version));
            Ok(())
        };
        match &mut edit.document_changes {
            Some(DocumentChanges::Edits(edits)) => {
                for edit in edits {
                    see(&mut edit.text_document.uri, edit.text_document.version)?;
                }
            }
            Some(DocumentChanges::Operations(operations)) => {
                for operation in operations {
                    match operation {
                        DocumentChangeOperation::Edit(edit) => {
                            see(&mut edit.text_document.uri, edit.text_document.version)?;
                        }
                        DocumentChangeOperation::Op(_) if !changes_files => return Err(EditProblem::FileOperations),
                        DocumentChangeOperation::Op(ResourceOp::Create(create)) => see(&mut create.uri, None)?,
                        DocumentChangeOperation::Op(ResourceOp::Delete(delete)) => see(&mut delete.uri, None)?,
                        // The new address stays as it is: it may differ from the old one only in capital letters.
                        DocumentChangeOperation::Op(ResourceOp::Rename(rename)) => see(&mut rename.old_uri, None)?,
                    }
                }
            }
            None => {
                if let Some(changes) = edit.changes.take() {
                    let mut renamed = HashMap::new();
                    for (mut uri, edits) in changes {
                        see(&mut uri, None)?;
                        renamed.entry(uri).or_insert_with(Vec::new).extend(edits);
                    }
                    edit.changes = Some(renamed);
                }
            }
        }
        versions.sort();
        versions.dedup();
        Ok((edit, versions))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditProblem {
    Outdated,
    /// It would create, rename or delete files, and the host does not do that. Its text alone would be half of it.
    FileOperations,
}
