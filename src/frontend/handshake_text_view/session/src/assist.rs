use std::ops::Range;
use std::sync::Arc;

use document_state::Actor;
use handshake_code_editor_highlight::HighlightScope;

use crate::document::{Change, TextDocument};
use crate::view::TextView;

/// One line of a list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListEntry {
    pub text: String,
    /// Shown behind it, less bright.
    pub detail: String,
    /// What kind of thing it is, for the picture before it.
    pub icon: Option<Icon>,
    /// Drawn with a line through it: it should no longer be used.
    pub old: bool,
}

/// What kind of thing a line of a list is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Text,
    Function,
    Field,
    Variable,
    Constant,
    Class,
    Interface,
    Struct,
    Enum,
    Module,
    Keyword,
    Snippet,
    Colour,
    File,
    Folder,
    /// A change that repairs something.
    Fix,
    Other,
}

/// A list that is drawn under a place of the text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct List {
    /// The byte under which it stands.
    pub at: usize,
    pub entries: Vec<ListEntry>,
    pub chosen: usize,
    /// More about the chosen entry, in Markdown, beside the list. Empty: nothing is shown.
    pub about: String,
}

/// A box with text at a place: an explanation, or the parameters of a call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tip {
    /// The byte above which it stands.
    pub at: usize,
    /// Markdown.
    pub text: String,
}

/// What a text behind a line, or a sign, is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Less bright than the text.
    Quiet,
    Error,
    Warning,
    Information,
    Added,
    Changed,
    Removed,
}

/// The place in the margin that a sign takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignLook {
    Bulb,
    Dot,
    Bar,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineSign {
    pub line: usize,
    pub look: SignLook,
    pub tone: Tone,
}

/// Text behind the end of a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Behind {
    pub line: usize,
    pub text: String,
    pub tone: Tone,
}

/// Words above a line, each of which can be pressed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Above {
    pub line: usize,
    pub words: Vec<String>,
}

/// Something shown between two letters that is not in the text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Between {
    /// The byte before which it stands.
    pub at: usize,
    pub text: String,
    /// A small square in this colour, as red, green, blue and how solid it is, before the text.
    pub swatch: Option<[u8; 4]>,
}

/// What is shown in and around some lines without being in the text. Lines count from 0, bytes are those of the document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Extras {
    pub behind: Vec<Behind>,
    pub above: Vec<Above>,
    pub between: Vec<Between>,
    /// Over the colours of the grammar, in order and without overlap.
    pub colours: Vec<(Range<usize>, HighlightScope)>,
    pub signs: Vec<LineSign>,
}

/// One of the things in [`Extras`] that can be pressed, by its place in the list that was given last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extra {
    Behind(usize),
    /// The entry, and which of its words.
    Above(usize, usize),
    Between(usize),
    Sign(usize),
}

/// A small editor between two rows, such as for a definition in another file. What is typed there goes into its document.
#[derive(Clone)]
pub struct Peek {
    /// It stands under this line.
    pub line: usize,
    /// How many rows high.
    pub rows: usize,
    pub title: String,
    pub document: Arc<TextDocument>,
    /// What is marked in it and is in sight first.
    pub at: Range<usize>,
}

/// What takes part in the typing from outside: snippets, completion, spelling, the marks of a note. The pane of a view calls it on the thread of the window, so nothing here may wait. Each function does
/// nothing unless it is written.
#[allow(unused_variables)]
pub trait Assist {
    /// A document was opened and is not shown yet: the moment for [`TextDocument::set_indent`] and
    /// [`TextDocument::set_eol`].
    fn opened(&mut self, document: &TextDocument) {}

    /// Before each frame: the moment to take what a thread of yours made, such as new marks.
    fn frame(&mut self, view: &mut TextView) {}

    /// Reads the clipboard of Windows while `read` is there: for a snippet that puts it in. Called right before
    /// [`Self::run`], [`Self::press`], [`Self::pick`], [`Self::menu_pick`], [`Self::typed`] and [`Self::moved`].
    fn clipboard(&mut self, read: &dyn Fn() -> Option<String>) {}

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

    /// Byte `at` was pressed while Ctrl was down, before the view gets it: go where it points to, or with `aside` (Alt
    /// was down too) show that beside this text. Whether it is taken.
    fn follow(&mut self, at: usize, aside: bool, view: &mut TextView, actor: Actor) -> bool {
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

    /// The pointer came to rest over byte `at`, or went away from the text.
    fn hovered(&mut self, at: Option<usize>, view: &mut TextView) {}

    /// The box to show now.
    fn tip(&self) -> Option<Tip> {
        None
    }

    /// The lines with words above them, of the whole text, in order. Asked before every drawing.
    fn lines_below_words(&self) -> Vec<usize> {
        Vec::new()
    }

    /// What to show in and around `lines`. Asked before every drawing, so it only gives what is there already.
    fn extras(&self, lines: Range<usize>) -> Extras {
        Extras::default()
    }

    /// The person pressed something of the last [`Self::extras`].
    fn press_extra(&mut self, which: Extra, view: &mut TextView, actor: Actor) {}

    /// The small editor to show now.
    fn peek(&self) -> Option<Peek> {
        None
    }

    /// The person closed the small editor.
    fn close_peek(&mut self, view: &mut TextView) {}

    /// Entries for the menu at byte `at`, which the person opens with the right button or the menu key.
    fn menu(&mut self, at: usize, view: &mut TextView) -> Vec<ListEntry> {
        Vec::new()
    }

    /// An entry of the last [`Self::menu`] was chosen.
    fn menu_pick(&mut self, entry: usize, view: &mut TextView, actor: Actor) {}
}
