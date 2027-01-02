//! Which page Handshake opens at its start.

/// The choice of a person, stored as its text ([`StartPage::id`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum StartPage {
    /// The tabs and the page of the last time.
    #[default]
    LastTime,
    Models,
    Chat,
    SwarmBoard,
    SwarmLanes,
    Today,
    Search,
    Graph,
    /// One note, by its id.
    Note(String),
    /// No tabs at all.
    Empty,
}

impl StartPage {
    /// What a person chooses from. A note is chosen in the list of notes.
    pub const CHOICES: &[StartPage] = &[
        Self::LastTime,
        Self::Models,
        Self::Chat,
        Self::SwarmBoard,
        Self::SwarmLanes,
        Self::Today,
        Self::Search,
        Self::Graph,
        Self::Empty,
    ];

    pub fn id(&self) -> String {
        match self {
            Self::LastTime => "last_time",
            Self::Models => "models",
            Self::Chat => "chat",
            Self::SwarmBoard => "swarm_board",
            Self::SwarmLanes => "swarm_lanes",
            Self::Today => "today",
            Self::Search => "search",
            Self::Graph => "graph",
            Self::Note(id) => return format!("note:{id}"),
            Self::Empty => "empty",
        }
        .to_owned()
    }

    /// `None` for a text this version does not know; the stored text then stays as it is.
    pub fn from_id(id: &str) -> Option<Self> {
        match id.strip_prefix("note:") {
            Some(note) => (!note.is_empty()).then(|| Self::Note(note.to_owned())),
            None => Self::CHOICES.iter().find(|page| page.id() == id).cloned(),
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::LastTime => "What was open last time",
            Self::Models => "Overview of models",
            Self::Chat => "Chat with a model",
            Self::SwarmBoard => "Swarm board",
            Self::SwarmLanes => "Swarm lanes",
            Self::Today => "Today's note",
            Self::Search => "Search",
            Self::Graph => "Graph",
            Self::Note(_) => "A note",
            Self::Empty => "Nothing",
        }
    }

    /// The choice from before there was one setting: three pages that could each be switched on.
    pub fn from_switches(swarm_board: bool, swarm_lanes: bool, chat: bool) -> Self {
        match (swarm_board, swarm_lanes, chat) {
            (_, _, true) => Self::Chat,
            (true, ..) => Self::SwarmBoard,
            (_, true, _) => Self::SwarmLanes,
            _ => Self::LastTime,
        }
    }
}

/// What the app does once at its start, after the workspace is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opening {
    /// Put the tabs of the last time back.
    pub last_tabs: bool,
    /// Bring this page to the front.
    pub page: Option<StartPage>,
    /// The chosen page that cannot be opened now, for a message to the person.
    pub missing: Option<StartPage>,
}

/// `opened_with_file`: the app was started to open a file, which then stays in front. `can_open` says whether a page is
/// there for this person in this workspace.
pub fn opening(choice: &StartPage, opened_with_file: bool, can_open: impl Fn(&StartPage) -> bool) -> Opening {
    let last_tabs = *choice != StartPage::Empty;
    let page = (!opened_with_file && !matches!(choice, StartPage::LastTime | StartPage::Empty)).then(|| choice.clone());
    match page {
        Some(page) if !can_open(&page) => Opening { last_tabs, page: None, missing: Some(page) },
        page => Opening { last_tabs, page, missing: None },
    }
}
