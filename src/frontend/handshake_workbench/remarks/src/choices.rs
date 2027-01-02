/// How the person wants remarks shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choices {
    /// Beside and behind their lines.
    pub visible: bool,
    pub open_list: OpenList,
    /// For [`when`](crate::when).
    pub relative_time: bool,
    /// An open thread is not higher than some rows, and scrolls.
    pub limited_height: bool,
    pub close_when_resolved: bool,
    /// Before a thread closes in which something was typed and not sent.
    pub ask_before_closing: bool,
}

/// When the list of all remarks shows by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenList {
    Never,
    /// Each time that a text with remarks opens.
    EveryText,
    FirstText,
    FirstUnresolved,
}
