use std::collections::HashMap;

use handshake_note_interface::{AllNotes, NoteError, NoteId};
use handshake_note_links::{around, links, FromNote, LinkedNotes, Place, SpotKind, Spots};
use handshake_note_parse::Derived;

/// More than a workspace has.
const ALL: usize = 1 << 30;

/// The kind of record that stands for the list of the notes that use a file. The id is the name of the file.
pub const USES: &str = "notes-media-uses";

/// Whether the path of a link, which has no `.md`, is the name of this file.
fn is_named(path: &str, file: &str) -> bool {
    let file = file.to_lowercase();
    let path = path.rsplit(['/', '\\']).next().unwrap_or(path).trim().to_lowercase();
    path == file || file.strip_suffix(".md").is_some_and(|file| path == file)
}

/// The notes that show this file of Notes Media or link to it, by title, with the places. It waits for the backend.
pub fn uses<N: AllNotes + LinkedNotes + ?Sized>(notes: &N, file: &str) -> Result<Vec<FromNote>, NoteError> {
    let wanted = Spots { kind: SpotKind::Block, note: None, words: file.to_lowercase(), limit: ALL };
    let mut places: HashMap<NoteId, Vec<Place>> = HashMap::new();
    for block in notes.spots(&wanted)? {
        for link in links(&block.text, &Derived::full(&block.text)) {
            if link.path.is_empty() || !is_named(&link.path, file) {
                continue;
            }
            let (around, inside) = around(&block.text, &[], &link.range);
            let range = block.range.start + link.range.start..block.range.start + link.range.end;
            let own = places.entry(block.note.clone()).or_default();
            // A list item can stand in the block of another one too.
            if own.iter().all(|place| place.range != range) {
                own.push(Place { range, around, inside });
            }
        }
    }
    if places.is_empty() {
        return Ok(Vec::new());
    }
    let notes = notes.list()?.into_iter();
    let mut using: Vec<FromNote> =
        notes.filter_map(|note| places.remove(&note.id).map(|places| FromNote { note, places })).collect();
    using.sort_by_cached_key(|from| from.note.title.to_lowercase());
    Ok(using)
}
