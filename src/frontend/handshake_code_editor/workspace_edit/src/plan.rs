use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use handshake_code_editor_files::{is_inside, read_text_file};
use handshake_code_editor_helper_process::FolderTrust;
use handshake_code_editor_panels_model::formatting::{apply_text_edits_to_string, LspTextEdit};
use handshake_code_editor_panels_model::path_from_lsp_uri;
use lsp_types::{DocumentChangeOperation, DocumentChanges, OneOf, ResourceOp, TextDocumentEdit, TextEdit, Url, WorkspaceEdit};

use crate::place::{after, before, now, same, within, Now};
use crate::{OpenDocument, Step};

/// What an edit would do. Nothing has changed yet.
#[derive(Debug, Clone)]
pub struct Plan {
    pub(crate) folder: PathBuf,
    pub(crate) edit: WorkspaceEdit,
    pub(crate) steps: Vec<Step>,
}

impl Plan {
    /// In the order in which they are done. Without any, the edit changes nothing.
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// Each step as a sentence, for the preview.
    pub fn sentences(&self) -> Vec<String> {
        self.steps.iter().map(|step| step.sentence(&self.folder)).collect()
    }

    /// Where the file at `path` will be; nothing when it will be in the Recycle Bin.
    pub fn place_of(&self, path: &Path) -> Option<PathBuf> {
        after(&self.steps, path)
    }
}

/// Reads what the edit would do in `folder`, which the person must trust. The error says why it cannot be done as a whole.
pub fn plan(
    edit: &WorkspaceEdit,
    folder: &Path,
    trust: &dyn FolderTrust,
    open: &[OpenDocument<'_>],
) -> Result<Plan, String> {
    if !trust.is_trusted(folder) {
        return Err("This folder is not trusted, so nothing in it is changed.".to_owned());
    }
    let mut planner = Planner { folder, open, steps: Vec::new() };
    match (&edit.document_changes, &edit.changes) {
        (Some(DocumentChanges::Edits(edits)), _) => {
            for edit in edits {
                planner.document(edit)?;
            }
        }
        (Some(DocumentChanges::Operations(operations)), _) => {
            for operation in operations {
                match operation {
                    DocumentChangeOperation::Edit(edit) => planner.document(edit)?,
                    DocumentChangeOperation::Op(operation) => planner.operation(operation)?,
                }
            }
        }
        (None, Some(changes)) => {
            // A map has no order, and the preview must look the same each time.
            let mut changes: Vec<_> = changes.iter().collect();
            changes.sort_by_key(|(uri, _)| uri.as_str());
            for (uri, edits) in changes {
                planner.text(uri, edits.iter().cloned().map(LspTextEdit::from_lsp).collect())?;
            }
        }
        (None, None) => {}
    }
    Ok(Plan { folder: folder.to_owned(), edit: edit.clone(), steps: planner.steps })
}

struct Planner<'a> {
    folder: &'a Path,
    open: &'a [OpenDocument<'a>],
    steps: Vec<Step>,
}

impl Planner<'_> {
    fn document(&mut self, edit: &TextDocumentEdit) -> Result<(), String> {
        let plain = |edit: &OneOf<TextEdit, lsp_types::AnnotatedTextEdit>| match edit {
            OneOf::Left(edit) => edit.clone(),
            OneOf::Right(edit) => edit.text_edit.clone(),
        };
        let edits = edit.edits.iter().map(plain).map(LspTextEdit::from_lsp).collect();
        self.text(&edit.text_document.uri, edits)
    }

    fn text(&mut self, uri: &Url, edits: Vec<LspTextEdit>) -> Result<(), String> {
        let path = self.path(uri)?;
        let before = match now(&self.steps, &path) {
            Now::Text(text) => text.to_owned(),
            Now::Empty => String::new(),
            Now::Nothing => return Err(self.say(&path, "is changed after it was renamed or deleted")),
            Now::Disk(before) => match self.opened(&before) {
                Some(document) => document.text.to_owned(),
                // A link to a file elsewhere stands in the folder, but its text does not.
                None if before.exists() && !is_inside(self.folder, &before) => {
                    return Err(self.say(&path, "is a link out of the folder"));
                }
                None => read_text_file(&before).map_err(|why| self.say(&path, &format!("cannot be read: {why}")))?.text,
            },
        };
        let after = apply_text_edits_to_string(&before, &edits)
            .map_err(|_| self.say(&path, "has another text than the one that this edit was made for"))?;
        if before != after {
            self.steps.push(Step::Text { path, before, after, places: edits.len() });
        }
        Ok(())
    }

    fn operation(&mut self, operation: &ResourceOp) -> Result<(), String> {
        match operation {
            ResourceOp::Create(create) => {
                let path = self.path(&create.uri)?;
                let options = create.options.as_ref();
                let overwrite = options.and_then(|options| options.overwrite).unwrap_or_default();
                let ignore = options.and_then(|options| options.ignore_if_exists).unwrap_or_default();
                if self.make_room(&path, overwrite, ignore)? {
                    self.steps.push(Step::Create { path });
                }
            }
            ResourceOp::Rename(rename) => {
                let (from, to) = (self.path(&rename.old_uri)?, self.path(&rename.new_uri)?);
                if !self.exists(&from) {
                    return Err(self.say(&from, "is to be renamed, but it is not there"));
                }
                // Only capital letters may change; then the new name is that of the file itself.
                let itself = same(&from, &to);
                if !itself && within(&to, &from).is_some() {
                    return Err(self.say(&from, "cannot be moved into itself"));
                }
                let options = rename.options.as_ref();
                let overwrite = options.and_then(|options| options.overwrite).unwrap_or_default();
                let ignore = options.and_then(|options| options.ignore_if_exists).unwrap_or_default();
                if from != to && (itself || self.make_room(&to, overwrite, ignore)?) {
                    self.steps.push(Step::Rename { from, to });
                }
            }
            ResourceOp::Delete(delete) => {
                let path = self.path(&delete.uri)?;
                let options = delete.options.as_ref();
                if self.exists(&path) {
                    let recursive = options.and_then(|options| options.recursive).unwrap_or_default();
                    self.delete(path, recursive)?;
                } else if !options.and_then(|options| options.ignore_if_not_exists).unwrap_or_default() {
                    return Err(self.say(&path, "is to be deleted, but it is not there"));
                }
            }
        }
        Ok(())
    }

    /// Whether there is, or will be, room at `path`. False when the edit leaves out this step for what is there.
    fn make_room(&mut self, path: &Path, overwrite: bool, ignore: bool) -> Result<bool, String> {
        match self.exists(path) {
            false => Ok(true),
            true if overwrite => self.delete(path.to_owned(), false).map(|()| true),
            true if ignore => Ok(false),
            true => Err(self.say(path, "is there already")),
        }
    }

    fn delete(&mut self, path: PathBuf, recursive: bool) -> Result<(), String> {
        let lost = self.open.iter().find(|document| {
            let now = after(&self.steps, document.path);
            document.unsaved && now.is_some_and(|now| within(&now, &path).is_some())
        });
        if let Some(document) = lost {
            return Err(self.say(document.path, "is to be deleted, but it has unsaved changes"));
        }
        let files = match now(&self.steps, &path) {
            Now::Disk(before) if is_folder(&before) => {
                let files = count(&before).map_err(|error| self.say(&path, &error.to_string()))?;
                let empty = files == 0 && fs::read_dir(&before).is_ok_and(|mut inside| inside.next().is_none());
                if !recursive && !empty {
                    return Err(self.say(&path, "is to be deleted, but the folder is not empty"));
                }
                Some(files)
            }
            _ => None,
        };
        self.steps.push(Step::Delete { path, files });
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        match now(&self.steps, path) {
            Now::Disk(before) => before.symlink_metadata().is_ok(),
            Now::Text(_) | Now::Empty => true,
            // A folder can hold something new although what was there is gone.
            Now::Nothing => false,
        }
    }

    fn opened(&self, path: &Path) -> Option<&OpenDocument<'_>> {
        self.open.iter().find(|document| same(document.path, path))
    }

    /// The path that an address means, when it may be changed.
    fn path(&self, uri: &Url) -> Result<PathBuf, String> {
        let path = path_from_lsp_uri(uri).filter(|path| path.is_absolute());
        let path = path.ok_or_else(|| format!("{uri} is no file, so nothing was changed."))?;
        let rest = within(&path, self.folder).filter(|rest| !rest.as_os_str().is_empty());
        let whole = path.components().all(|part| !matches!(part, Component::ParentDir | Component::CurDir));
        // What a program puts there, Git runs later.
        let git = path.components().any(|part| same(part.as_ref(), OsStr::new(".git").as_ref()));
        // A link that leads out is no way in. What a step of the edit makes is not there yet.
        let origin = before(&self.steps, &path).unwrap_or_else(|| path.clone());
        let parent = origin.ancestors().skip(1).find(|parent| parent.exists());
        if rest.is_none() || !whole || git || !parent.is_some_and(|parent| is_inside(self.folder, parent)) {
            return Err(self.say(&path, "may not be changed by a language server"));
        }
        Ok(path)
    }

    fn say(&self, path: &Path, what: &str) -> String {
        let short = path.strip_prefix(self.folder).unwrap_or(path);
        format!("{} {what}. Nothing was changed.", short.display())
    }
}

/// A link to a folder is no folder: only the link goes.
fn is_folder(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|data| data.is_dir())
}

fn count(folder: &Path) -> std::io::Result<usize> {
    let mut files = 0;
    let mut folders = vec![folder.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() { folders.push(entry.path()) } else { files += 1 }
        }
    }
    Ok(files)
}
