//! What a person can choose about the tabs, as plain data.

/// Where the tab of a newly opened file goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NewTab {
    First,
    Last,
    /// Before the one in front.
    Before,
    /// Behind the one in front.
    #[default]
    Behind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabChoices {
    /// A file that is only looked at gives its tab to the next one.
    pub previews: bool,
    pub new_tab: NewTab,
    /// Opening to the side makes a side below, and not to the right.
    pub beside_is_below: bool,
    /// A file with a tab in another side is shown there, and not also here.
    pub shows_where_open: bool,
    /// When the tab in front is closed, the file that was used before it comes. Else the last tab.
    pub goes_to_recent: bool,
    /// The tab of a file that another program deleted closes, unless it has unsaved text.
    pub closes_deleted: bool,
}

impl Default for TabChoices {
    fn default() -> Self {
        Self {
            previews: true,
            new_tab: NewTab::default(),
            beside_is_below: false,
            shows_where_open: false,
            goes_to_recent: true,
            closes_deleted: false,
        }
    }
}
