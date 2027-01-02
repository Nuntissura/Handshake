//! Code blocks of notes that are open in the code editor. The code goes back into its block and the note stores itself:
//! there is no second copy.

use std::collections::HashMap;

use crate::code_saving::Mark;

#[derive(Debug, Clone, PartialEq)]
pub struct NoteBlock {
    pub document_id: String,
    pub path: Vec<usize>,
    /// The note as it was when the block was opened or last stored its code. A note that changed since is refused.
    pub expected_note: serde_json::Value,
    pub expected_text: String,
}

#[derive(Debug, Clone, Copy)]
struct Saving {
    /// The version of the note before this save.
    note_version: u64,
    mark: Mark,
}

/// What opening a block again means for the editor that already shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reopened {
    AsItWas,
    /// The note changed and the editor has no edits of its own: it shows the new code.
    ShowAnew,
    /// The note changed and so did the editor: the editor keeps its text, and saving it is refused.
    BothChanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub id: String,
    pub document_id: String,
    pub note_version: u64,
}

#[derive(Debug, Default)]
pub struct NoteBlocks {
    open: HashMap<String, NoteBlock>,
    saving: HashMap<String, Saving>,
}

impl NoteBlocks {
    pub fn holds(&self, id: &str) -> bool {
        self.open.contains_key(id)
    }

    pub fn is_idle(&self) -> bool {
        self.saving.is_empty()
    }

    /// `edited` says whether the editor of this block has unsaved text; nothing when there is no such editor.
    pub fn open(&mut self, id: &str, block: NoteBlock, edited: Option<bool>) -> Reopened {
        let changed = self.open.get(id).is_some_and(|open| {
            open.expected_note != block.expected_note || open.expected_text != block.expected_text
        });
        let reopened = match edited.filter(|_| changed) {
            None => Reopened::AsItWas,
            Some(false) if !self.saving.contains_key(id) => Reopened::ShowAnew,
            Some(_) => Reopened::BothChanged,
        };
        if reopened == Reopened::ShowAnew {
            self.open.remove(id);
        }
        self.open.entry(id.to_owned()).or_insert(block);
        reopened
    }

    /// The block to put the code into, or why not now.
    pub fn to_save(&self, id: &str) -> Result<&NoteBlock, String> {
        let block = self.open.get(id);
        let block = block.ok_or_else(|| format!("Rich code save failed: code block binding '{id}' is unavailable"))?;
        match self.saving.contains_key(id) {
            true => Err("Rich code save is already in flight; retry after it completes".to_owned()),
            false => Ok(block),
        }
    }

    /// The code is in the note, which now stores itself. `now` is the block as it is there.
    pub fn put(&mut self, id: &str, now: NoteBlock, note_version: u64, mark: Mark) {
        self.open.insert(id.to_owned(), now);
        self.saving.insert(id.to_owned(), Saving { note_version, mark });
    }

    /// The saves that wait for their note.
    pub fn waiting(&mut self) -> Vec<Waiting> {
        let open = &self.open;
        self.saving.retain(|id, _| open.contains_key(id));
        let waiting = |(id, saving): (&String, &Saving)| Waiting {
            id: id.clone(),
            document_id: open[id].document_id.clone(),
            note_version: saving.note_version,
        };
        self.saving.iter().map(waiting).collect()
    }

    /// The note is stored or refused. Which text that was about.
    pub fn ended(&mut self, id: &str) -> Option<Mark> {
        self.saving.remove(id).map(|saving| saving.mark)
    }

    pub fn close(&mut self, id: &str) {
        self.open.remove(id);
        self.saving.remove(id);
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}
