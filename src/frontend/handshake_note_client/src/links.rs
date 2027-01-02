//! The links between notes, which the backend gives under the address of Loom.

use handshake_note_interface::{Acted, NoteError, NoteId};
use handshake_note_links::{
    FromNote, LinkMentions, LinkedNotes, Named, RenameBlock, RenameHeading, SpotFound, Spots, Tag,
};
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::{error, NoteClient, LONG};

impl NoteClient {
    fn loom<R: DeserializeOwned>(&self, path: &str, body: Option<&impl Serialize>) -> Result<R, NoteError> {
        let method = if body.is_some() { Method::POST } else { Method::GET };
        self.ask(method, &format!("/loom/notes/{path}"), body, LONG).map_err(error)
    }
}

impl LinkedNotes for NoteClient {
    fn names(&self, known: Option<u64>) -> Result<Option<(u64, Vec<Named>)>, NoteError> {
        self.loom("names", Some(&known))
    }

    fn spots(&self, wanted: &Spots) -> Result<Vec<SpotFound>, NoteError> {
        self.loom("spots", Some(wanted))
    }

    fn tags(&self) -> Result<Vec<Tag>, NoteError> {
        self.loom("tags", None::<&()>)
    }

    fn name_block(&self, block: &SpotFound) -> Result<String, NoteError> {
        self.loom("blocks/name", Some(block))
    }

    fn links_to(&self, note: &NoteId) -> Result<Vec<FromNote>, NoteError> {
        self.loom(&format!("{}/links", note.0), None::<&()>)
    }

    fn mentions_of(&self, note: &NoteId) -> Result<Vec<FromNote>, NoteError> {
        self.loom(&format!("{}/mentions", note.0), None::<&()>)
    }

    fn link_mentions(&self, to: &NoteId, which: &LinkMentions) -> Result<Acted, NoteError> {
        self.loom(&format!("{}/mentions/link", to.0), Some(which))
    }

    fn rename_heading(&self, note: &NoteId, rename: &RenameHeading) -> Result<Acted, NoteError> {
        self.loom(&format!("{}/headings/rename", note.0), Some(rename))
    }

    fn rename_block(&self, note: &NoteId, rename: &RenameBlock) -> Result<Acted, NoteError> {
        self.loom(&format!("{}/blocks/rename", note.0), Some(rename))
    }
}
