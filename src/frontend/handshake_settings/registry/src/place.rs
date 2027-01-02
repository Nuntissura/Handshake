/// Where a setting is found in the settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Place {
    // Of the whole app.
    Appearance,
    TabsAndWindows,
    Shortcuts,
    Accessibility,
    UpdatesAndSafety,
    Notes,
    // Under Notes.
    Editor,
    FilesAndLinks,
    Languages,
    Terminal,
    Git,
    DebuggingAndTasks,
    Search,
    NoteFeatures,
    AiHelp,
    Dependencies,
}

impl Place {
    /// In the order of the screen.
    pub const ALL: [Self; 16] = [
        Self::Appearance,
        Self::TabsAndWindows,
        Self::Shortcuts,
        Self::Accessibility,
        Self::UpdatesAndSafety,
        Self::Notes,
        Self::Editor,
        Self::FilesAndLinks,
        Self::Languages,
        Self::Terminal,
        Self::Git,
        Self::DebuggingAndTasks,
        Self::Search,
        Self::NoteFeatures,
        Self::AiHelp,
        Self::Dependencies,
    ];

    /// The name for models and for a link to this page. It does not change.
    pub fn id(self) -> &'static str {
        match self {
            Self::Appearance => "settings.appearance",
            Self::TabsAndWindows => "settings.tabs-and-windows",
            Self::Shortcuts => "settings.shortcuts",
            Self::Accessibility => "settings.accessibility",
            Self::UpdatesAndSafety => "settings.updates-and-safety",
            Self::Notes => "settings.notes",
            Self::Editor => "settings.notes.editor",
            Self::FilesAndLinks => "settings.notes.files-and-links",
            Self::Languages => "settings.notes.languages",
            Self::Terminal => "settings.notes.terminal",
            Self::Git => "settings.notes.git",
            Self::DebuggingAndTasks => "settings.notes.debugging-and-tasks",
            Self::Search => "settings.notes.search",
            Self::NoteFeatures => "settings.notes.note-features",
            Self::AiHelp => "settings.notes.ai-help",
            Self::Dependencies => "settings.notes.dependencies",
        }
    }

    pub fn by_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|place| place.id() == id)
    }

    /// The name on the screen.
    pub fn title(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::TabsAndWindows => "Tabs and windows",
            Self::Shortcuts => "Shortcuts",
            Self::Accessibility => "Accessibility",
            Self::UpdatesAndSafety => "Updates and safety",
            Self::Notes => "Notes",
            Self::Editor => "Editor",
            Self::FilesAndLinks => "Files and links",
            Self::Languages => "Languages",
            Self::Terminal => "Terminal",
            Self::Git => "Git",
            Self::DebuggingAndTasks => "Debugging and tasks",
            Self::Search => "Search",
            Self::NoteFeatures => "Note features",
            Self::AiHelp => "AI help",
            Self::Dependencies => "Dependencies",
        }
    }

    /// The page that this one is a sub tab of.
    pub fn above(self) -> Option<Self> {
        self.id().starts_with("settings.notes.").then_some(Self::Notes)
    }
}
