//! Who gets the keys of a code pane: always exactly one target, decided here and nowhere else.

/// The one place a typed character, a composed text, a paste and a shortcut go to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyboardTarget {
    Code,
    Rename,
    SymbolPalette,
    GoToLine,
    Find,
    /// Another text field or another pane.
    Elsewhere,
}

/// What is open and chosen at the moment of a key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyboardState {
    pub rename_open: bool,
    pub symbol_palette_open: bool,
    pub goto_line_open: bool,
    /// The find bar is open and the person's last choice was the bar, not the code.
    pub find_chosen: bool,
    /// A text field that is not part of this editor has the focus.
    pub other_field_focused: bool,
    /// The person works in another pane.
    pub other_pane_chosen: bool,
}

impl KeyboardState {
    /// An open box keeps the keys, also in the frame that opens it and while the window is in the background.
    pub fn target(self) -> KeyboardTarget {
        if self.other_pane_chosen {
            KeyboardTarget::Elsewhere
        } else if self.rename_open {
            KeyboardTarget::Rename
        } else if self.symbol_palette_open {
            KeyboardTarget::SymbolPalette
        } else if self.goto_line_open {
            KeyboardTarget::GoToLine
        } else if self.other_field_focused {
            KeyboardTarget::Elsewhere
        } else if self.find_chosen {
            KeyboardTarget::Find
        } else {
            KeyboardTarget::Code
        }
    }
}

impl KeyboardTarget {
    /// Whether a key may change who gets the next one: it opens a box, or it confirms or leaves the open one.
    pub fn hands_over(self, opens: bool, confirms_or_leaves: bool) -> bool {
        match self {
            Self::Code => opens,
            Self::GoToLine => opens || confirms_or_leaves,
            Self::Rename | Self::SymbolPalette | Self::Find => confirms_or_leaves,
            Self::Elsewhere => false,
        }
    }
}

/// Takes the keyboard events out that come after the first one that `hands_over`, or all of them while the target is
/// not `ready`. They are for the next frame; everything else stays.
pub fn hold_back<E>(
    events: &mut Vec<E>,
    ready: bool,
    hands_over: impl Fn(&E) -> bool,
    is_keyboard: impl Fn(&E) -> bool,
) -> Vec<E> {
    let from = if ready {
        events.iter().position(hands_over).map_or(events.len(), |at| at + 1)
    } else {
        0
    };
    let (held, stay): (Vec<E>, Vec<E>) = events.drain(from..).partition(|event| is_keyboard(event));
    events.extend(stay);
    held
}
