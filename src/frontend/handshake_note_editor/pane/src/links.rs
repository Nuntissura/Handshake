//! Links in a note: which one was followed, and where something lands that is dragged over the text.

use handshake_note_structure::What;
use kumihimo_ui::geom::Point;

use crate::pane::NotePane;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKind {
    /// `[[target]]`
    Wiki,
    /// `[text](target)` or an address.
    Markdown,
    Embed,
}

/// A link that the person or a model followed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Followed {
    /// As it stands in the note, without the shown text.
    pub target: String,
    pub kind: LinkKind,
    pub in_new_tab: bool,
}

impl NotePane {
    /// Follows the link at this byte. False: there is none.
    pub(crate) fn follow_link(&mut self, at: usize, in_new_tab: bool) -> bool {
        // The innermost one counts.
        let found = self.shown.note.pieces_at(at).into_iter().rev().find_map(|(_, piece)| match &piece.what {
            What::Wiki { target } => Some((target.clone(), LinkKind::Wiki)),
            What::Link { target } => Some((target.clone(), LinkKind::Markdown)),
            What::Embed { target, .. } => Some((target.clone(), LinkKind::Embed)),
            _ => None,
        });
        let Some((target, kind)) = found else { return false };
        self.followed = Some(Followed { target, kind, in_new_tab });
        true
    }

    /// The link that was followed since the last time. The part that holds the pane opens it.
    pub fn take_followed(&mut self) -> Option<Followed> {
        self.followed.take()
    }

    /// The place in the text at a point of the part.
    pub fn byte_at(&self, at: Point) -> Option<usize> {
        self.contains(at).then(|| self.hit(at))?.map(|(byte, _)| byte)
    }

    /// Something is dragged over the text: shows where it would land. `None`: it is gone.
    pub fn drop_at(&mut self, at: Option<Point>) {
        self.landing = at.and_then(|at| self.byte_at(at));
    }
}
