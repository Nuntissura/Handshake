use std::path::Path;

use document_state::Actor;

use crate::document::{Change, TextDocument};
use crate::view::TextView;

/// One line of a list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListEntry {
    pub text: String,
    /// Shown behind it, less bright.
    pub detail: String,
}

/// A list that is drawn under a place of the text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct List {
    /// The byte under which it stands.
    pub at: usize,
    pub entries: Vec<ListEntry>,
    pub chosen: usize,
}

/// What takes part in the typing from outside: snippets, completion, spelling, the rules of `.editorconfig`, the marks
/// of a note. The pane of a view calls it on the thread of the window, so nothing here may wait. Each function does
/// nothing unless it is written.
#[allow(unused_variables)]
pub trait Assist {
    /// The name of an encoding, such as `utf-8-bom`, for a file that does not exist yet.
    fn charset(&mut self, path: &Path) -> Option<String> {
        None
    }

    /// A document was opened and is not shown yet: the moment for [`TextDocument::set_indent`] and
    /// [`TextDocument::set_eol`].
    fn opened(&mut self, document: &TextDocument) {}

    /// The person, or a model, saves. What is changed here with [`TextDocument::change`] is saved too.
    fn saving(&mut self, document: &TextDocument, actor: Actor) {}

    /// Before each frame: the moment to take what a thread of yours made, such as new marks.
    fn frame(&mut self, view: &mut TextView) {}

    /// What holds now for the conditions of shortcuts, by the names of `handshake_shortcuts`: `suggestWidgetVisible`
    /// while there is a list, `inSnippetMode` in a snippet. With these the keys come as the commands for it.
    fn context(&self) -> Vec<&'static str> {
        Vec::new()
    }

    /// A command of `handshake_shortcuts`, before the view gets it: one of its own, such as `accept_completion`, or one
    /// of the view. Whether it is taken.
    fn run(&mut self, command: &str, view: &mut TextView, actor: Actor) -> bool {
        false
    }

    /// The main button went down at byte `at`, before the view gets it. Whether it is taken.
    fn press(&mut self, at: usize, clicks: u32, view: &mut TextView, actor: Actor) -> bool {
        false
    }

    /// The text changed, by anyone. The cursors of the view have followed already.
    fn changed(&mut self, change: &Change, view: &mut TextView) {}

    /// Text was typed in this view, after [`Self::changed`]. Not for pasted text.
    fn typed(&mut self, text: &str, view: &mut TextView, actor: Actor) {}

    /// The cursors moved without a change of the text, or the view got or lost the keyboard.
    fn moved(&mut self, view: &mut TextView, focused: bool) {}

    /// The list to show now.
    fn list(&self) -> Option<List> {
        None
    }

    /// The person pressed this entry of [`Self::list`].
    fn pick(&mut self, entry: usize, view: &mut TextView, actor: Actor) {}

    /// Entries for the menu at byte `at`, which the person opens with the right button or the menu key.
    fn menu(&mut self, at: usize, view: &mut TextView) -> Vec<ListEntry> {
        Vec::new()
    }

    /// An entry of the last [`Self::menu`] was chosen.
    fn menu_pick(&mut self, entry: usize, view: &mut TextView, actor: Actor) {}
}
