//! What the list says about each offer.

use handshake_note_interface::NoteId;
use handshake_note_link_finding::{Offer, Offers, Wanted};
use handshake_note_links::SpotFound;
use handshake_text_view_session::{Icon, ListEntry};

/// The longest passage in a list, in characters.
const LONGEST: usize = 90;

fn one_line(text: &str) -> String {
    let mut words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = words.char_indices().nth(LONGEST) {
        words.truncate(end);
        words.push('\u{2026}');
    }
    words
}

pub(crate) fn entry(offers: &Offers, offer: &Offer, note: &NoteId, wanted: &Wanted) -> ListEntry {
    let title = |id: &str| offers.names.get(id).map(|named| named.title.clone()).unwrap_or_default();
    // Of the note itself there is no need to say which one it is.
    let elsewhere = |spot: &SpotFound, what: String| {
        if spot.note == *note { what } else { format!("{what} {}", title(&spot.note.0)).trim().to_owned() }
    };
    let (text, detail, icon) = match offer {
        Offer::Note { id, other: Some(other) } => {
            (other.clone(), format!("other name of {}", title(id)), Some(Icon::File))
        }
        Offer::Note { id, other: None } => {
            let folder = offers.names.get(id).map(|named| named.folder.clone()).unwrap_or_default();
            (title(id), folder, Some(Icon::File))
        }
        Offer::Heading(spot) => (one_line(&spot.text), elsewhere(spot, format!("H{}", spot.level)), None),
        Offer::Block(spot) => {
            let name = spot.name.as_ref().map(|name| format!("^{name}")).unwrap_or_default();
            (one_line(&spot.text), elsewhere(spot, name), None)
        }
        Offer::Shown { id, .. } => {
            let shown = wanted.shown.as_deref().map(str::trim).filter(|shown| !shown.is_empty());
            let text = shown.map_or_else(|| "Type the text that the link shows".to_owned(), str::to_owned);
            (text, format!("link to {}", title(id)), None)
        }
        Offer::Tag(tag) => {
            let notes = if tag.notes == 1 { "1 note".to_owned() } else { format!("{} notes", tag.notes) };
            (format!("#{}", tag.name), notes, None)
        }
    };
    ListEntry { text, detail, icon, old: false }
}
