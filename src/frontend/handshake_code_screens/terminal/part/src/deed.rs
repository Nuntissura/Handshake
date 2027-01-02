use handshake_terminal_panel::screen::Search;
use handshake_terminal_panel::{Goal, TerminalId};

/// What the person can have done with a key, a button or a menu.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Deed {
    /// A new tab, with the shell of this name.
    New(Option<String>),
    /// Without a shell, the one of this terminal again.
    Split,
    Close { terminal: TerminalId, sure: bool },
    Restart(TerminalId),
    Show(TerminalId),
    NextTab { back: bool },
    NextPane { back: bool },
    MoveTab { back: bool },
    /// Gives the pane a tab of its own.
    Unsplit,
    /// Puts the terminal beside that of the tab before it.
    Join,
    Copy,
    CopyText(String),
    Paste,
    PasteText { terminal: TerminalId, text: String },
    SelectAll,
    /// Selected text or a file of another part, in the terminal in front or a new one.
    Run(String),
    RunAgain(TerminalId, u64),
    CopyOutput(TerminalId, u64),
    GoTo(String),
    JumpToCommand { back: bool },
    ScrollPage { back: bool },
    Suggest,
    Name(String),
    Icon(Option<String>),
    Color(Option<String>),
    /// Opens the file at its line, or asks first when it is an address.
    Follow(Goal),
    OpenWeb(String),
    OpenOutside(String),
    TakeOver(TerminalId),
    GiveBack(TerminalId),
    Find(Search),
    FindNext { back: bool },
    CloseWindow,
    /// Opens a list, a question or a field.
    Ask(Asks),
    /// Nothing: the answer no.
    Nothing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Asks {
    Menu,
    Shells,
    OutsideShells,
    Terminals,
    RecentCommands,
    RecentFolders,
    Find,
    Name,
    Icon,
    Color,
}
