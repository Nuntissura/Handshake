//! The tags of a workspace: their list, the page of one tag, and following a tag from a note.
//!
//! The host calls [`Tags::update`] with what the person did and what the backend answered, sends the questions that come
//! back, and draws [`Tags::list`] and [`Tags::hub`].

use std::time::{Duration, Instant};

use handshake_app_state_newest::Newest;

/// A visible page is not loaded again sooner than this after a save.
const REFRESH_PAUSE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub id: String,
    pub title: String,
    /// Until it is known, the list shows a dash.
    pub members: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub id: String,
    pub title: String,
    pub content_type: String,
}

/// A block that can get the tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Clone, Default)]
pub struct TagList {
    /// By title.
    pub tags: Vec<Tag>,
    pub loading: bool,
    pub error: Option<String>,
}

/// The page of one tag.
#[derive(Debug, Clone, Default)]
pub struct Hub {
    pub id: String,
    pub title: String,
    pub members: Vec<Member>,
    pub candidates: Vec<Candidate>,
    pub loading: bool,
    /// A block is getting the tag.
    pub adding: bool,
    pub error: Option<String>,
    /// The click of a model that opened this page.
    action: Option<u64>,
}

/// What a tag in a note points to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reference {
    Hub(String),
    Name { canonical: String, label: String },
    /// An old note that does not say which tag it means.
    Unclear,
    NotATag,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Open { id: String, action: Option<u64> },
    Back,
    ReloadList,
    ReloadHub,
    Search(String),
    /// Give this block the tag of the page.
    Add { block: String },
    Follow(Reference),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    List,
    Hub(String),
    Count(String),
    Search(String),
    Add { block: String, hub: String },
    Name(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub number: u64,
    pub workspace: String,
    pub question: Question,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Named {
    Missing,
    One(String),
    Several,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    List(Vec<Tag>),
    Hub { title: String, members: Vec<Member> },
    Candidates(Vec<Candidate>),
    Added,
    Name(Named),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub number: u64,
    pub result: Result<Found, String>,
}

#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    pub workspace: &'a str,
    /// Some pane holds the tags, maybe behind another tab.
    pub open: bool,
    pub shown: bool,
    /// Changes whenever a note with links was saved.
    pub links_revision: u64,
}

/// What became of a click of a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Navigation {
    Reached(u64),
    /// The page did not load or was left.
    Left(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeReason {
    /// A note was saved a moment ago: the visible list loads again after the pause.
    RefreshAfterSave,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wake {
    pub after: Duration,
    pub reason: WakeReason,
}

#[derive(Debug, Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    /// A new line for the status; `Some(None)` clears it.
    pub status: Option<Option<String>>,
    pub navigation: Vec<Navigation>,
    pub changed: bool,
    pub wake: Option<Wake>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Place {
    List,
    Hub,
    Count(String),
    Search,
    Add,
    Name,
}

#[derive(Debug, Default)]
pub struct Tags {
    pub list: TagList,
    pub hub: Option<Hub>,
    workspace: String,
    visit: u64,
    asked: Newest<Place>,
    list_is_current: bool,
    following: Option<Reference>,
    shown_revision: Option<u64>,
    refreshed: Option<Instant>,
}

impl Tags {
    /// Counts the changes of workspace, so that coming back is not the same visit.
    pub fn visit(&self) -> u64 {
        self.visit
    }

    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    pub fn update(&mut self, now: Instant, inputs: Inputs, acts: Vec<Act>, answers: Vec<Answer>) -> Update {
        let mut update = Update::default();
        if inputs.workspace != self.workspace {
            self.enter(inputs.workspace);
            update.changed = true;
        }
        let quiet = self.follow_saves(now, inputs, &mut update);
        if inputs.open && !self.list_is_current {
            self.load_list(quiet, &mut update);
        }
        for answer in answers {
            self.take(answer, &mut update);
        }
        for act in acts {
            self.act(act, &mut update);
        }
        self.follow_hub_reference(&mut update);
        update
    }

    fn enter(&mut self, workspace: &str) {
        let (mut asked, visit) = (std::mem::take(&mut self.asked), self.visit + 1);
        asked.clear();
        *self = Self { workspace: workspace.to_owned(), visit, asked, ..Self::default() };
    }

    /// A visible list loads again when it comes into view and after a save. Returns whether that goes unseen.
    fn follow_saves(&mut self, now: Instant, inputs: Inputs, update: &mut Update) -> bool {
        if !inputs.shown {
            self.shown_revision = None;
            return false;
        }
        if self.shown_revision == Some(inputs.links_revision) {
            return false;
        }
        let quiet = self.shown_revision.is_some();
        let since = self.refreshed.filter(|_| quiet).map(|at| now.saturating_duration_since(at));
        if let Some(after) = since.and_then(|since| REFRESH_PAUSE.checked_sub(since)).filter(|wait| !wait.is_zero()) {
            update.wake = Some(Wake { after, reason: WakeReason::RefreshAfterSave });
            return false;
        }
        self.refreshed = Some(now);
        self.shown_revision = Some(inputs.links_revision);
        self.list_is_current = false;
        quiet
    }

    fn ask(&mut self, place: Place, question: Question, update: &mut Update) {
        let number = self.asked.ask(place, ());
        update.asks.push(Ask { number, workspace: self.workspace.clone(), question });
    }

    fn load_list(&mut self, quiet: bool, update: &mut Update) {
        self.list_is_current = true;
        if !quiet {
            self.list.loading = self.list.tags.is_empty();
            self.list.error = None;
        }
        self.ask(Place::List, Question::List, update);
    }

    fn open(&mut self, id: String, action: Option<u64>, update: &mut Update) {
        self.leave_hub(update);
        self.hub = Some(Hub { id: id.clone(), title: id.clone(), loading: true, action, ..Hub::default() });
        self.ask(Place::Hub, Question::Hub(id), update);
        update.changed = true;
    }

    fn leave_hub(&mut self, update: &mut Update) {
        for place in [Place::Hub, Place::Search, Place::Add] {
            self.asked.cancel(&place);
        }
        update.navigation.extend(self.hub.take().and_then(|hub| hub.action).map(Navigation::Left));
    }

    fn stop_following(&mut self) {
        self.following = None;
        self.asked.cancel(&Place::Name);
    }

    fn act(&mut self, act: Act, update: &mut Update) {
        match act {
            Act::Open { id, action } => {
                self.stop_following();
                update.status = Some(None);
                self.open(id, action, update);
            }
            Act::Back => {
                self.stop_following();
                update.status = Some(None);
                self.leave_hub(update);
                update.changed = true;
            }
            Act::ReloadList => {
                self.list.loading = true;
                self.list.error = None;
                self.list_is_current = true;
                self.ask(Place::List, Question::List, update);
            }
            Act::ReloadHub => {
                let Some(hub) = &mut self.hub else { return };
                hub.loading = true;
                hub.error = None;
                let id = hub.id.clone();
                self.ask(Place::Hub, Question::Hub(id), update);
            }
            Act::Search(text) => self.ask(Place::Search, Question::Search(text), update),
            Act::Add { block } => {
                let Some(hub) = self.hub.as_mut().filter(|hub| !hub.adding) else { return };
                hub.adding = true;
                hub.error = None;
                let question = Question::Add { block, hub: hub.id.clone() };
                self.ask(Place::Add, question, update);
            }
            Act::Follow(reference) => self.follow(reference, update),
        }
    }

    fn follow(&mut self, reference: Reference, update: &mut Update) {
        self.stop_following();
        update.status = Some(None);
        match reference {
            Reference::Hub(_) => self.following = Some(reference),
            Reference::Name { ref canonical, ref label } => {
                update.status = Some(Some(format!("Resolving tag '{label}'...")));
                self.ask(Place::Name, Question::Name(canonical.clone()), update);
                self.following = Some(reference);
            }
            Reference::Unclear => {
                let text = "This tag reference needs explicit resolution; the stored value and label are unchanged";
                update.status = Some(Some(text.to_owned()));
            }
            Reference::NotATag => update.status = Some(Some("This reference is not a tag".to_owned())),
        }
    }

    /// A tag that is stored by its id opens as soon as the list has it.
    fn follow_hub_reference(&mut self, update: &mut Update) {
        let Some(Reference::Hub(id)) = &self.following else { return };
        let id = id.clone();
        if self.list.tags.iter().any(|tag| tag.id == id) {
            self.following = None;
            self.open(id, None, update);
        } else if self.list_is_current && !self.asked.is_waiting(&Place::List) && self.list.error.is_none() {
            self.following = None;
            update.status = Some(Some(format!("Tag hub '{id}' was not found")));
        }
    }

    fn take(&mut self, answer: Answer, update: &mut Update) {
        let Some((place, ())) = self.asked.answered(answer.number) else { return };
        update.changed = true;
        match (place, answer.result) {
            (Place::List, Ok(Found::List(tags))) => self.show_list(tags, update),
            (Place::List, Err(error)) => {
                self.list.loading = false;
                self.list.error = Some(error);
            }
            // A count that cannot be had leaves the old one or the dash.
            (Place::Count(id), Ok(Found::Hub { members, .. })) => self.set_count(&id, members.len()),
            (Place::Hub, Ok(Found::Hub { title, members })) => {
                let Some(hub) = &mut self.hub else { return };
                if !title.trim().is_empty() {
                    hub.title = title;
                }
                hub.loading = false;
                hub.error = None;
                update.navigation.extend(hub.action.map(Navigation::Reached));
                let (id, count) = (hub.id.clone(), members.len());
                hub.members = members;
                self.set_count(&id, count);
            }
            (Place::Hub, Err(error)) => {
                let Some(hub) = &mut self.hub else { return };
                hub.loading = false;
                hub.error = Some(error);
                update.navigation.extend(hub.action.take().map(Navigation::Left));
            }
            (Place::Search, Ok(Found::Candidates(candidates))) => {
                if let Some(hub) = &mut self.hub {
                    hub.candidates = candidates;
                }
            }
            (Place::Search, Err(error)) => {
                if let Some(hub) = &mut self.hub {
                    hub.error = Some(error);
                }
            }
            (Place::Add, result) => {
                let Some(hub) = &mut self.hub else { return };
                hub.adding = false;
                let id = hub.id.clone();
                match result {
                    Ok(_) => self.ask(Place::Hub, Question::Hub(id), update),
                    Err(error) => hub.error = Some(error),
                }
            }
            (Place::Name, result) => self.take_name(result, update),
            _ => {}
        }
    }

    fn show_list(&mut self, mut tags: Vec<Tag>, update: &mut Update) {
        let uncounted: Vec<_> = tags.iter().filter(|tag| tag.members.is_none()).map(|tag| tag.id.clone()).collect();
        // The known count stays until the new one is there.
        for tag in tags.iter_mut().filter(|tag| tag.members.is_none()) {
            tag.members = self.list.tags.iter().find(|known| known.id == tag.id).and_then(|known| known.members);
        }
        tags.sort_by_cached_key(|tag| (tag.title.to_lowercase(), tag.id.clone()));
        self.list = TagList { tags, loading: false, error: None };
        for id in uncounted {
            self.ask(Place::Count(id.clone()), Question::Count(id), update);
        }
    }

    fn set_count(&mut self, id: &str, count: usize) {
        if let Some(tag) = self.list.tags.iter_mut().find(|tag| tag.id == id) {
            tag.members = u32::try_from(count).ok().or(tag.members);
        }
    }

    fn take_name(&mut self, result: Result<Found, String>, update: &mut Update) {
        let Some(Reference::Name { canonical, .. }) = self.following.take() else { return };
        let text = match result {
            Ok(Found::Name(Named::One(id))) => {
                update.status = Some(None);
                return self.open(id, None, update);
            }
            Ok(Found::Name(Named::Several)) => format!(
                "Tag '{canonical}' matches multiple hubs; choose a hub explicitly. The reference is unchanged"
            ),
            Ok(_) => format!("Tag '{canonical}' was not found; the reference is unchanged"),
            Err(error) => format!("Tag resolution failed: {error}. The reference is unchanged"),
        };
        update.status = Some(Some(text));
    }
}
