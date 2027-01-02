//! The remarks of the open texts and of the workspace, and the requests for them.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use handshake_remarks::{all, moved, threads, Ask, Choices, On, OpenList, Place, TextRemarks, Thread};
use handshake_shell_part::backend::{AuthenticatedRequest, Method, Running};
use handshake_shell_part::PartWaker;
use handshake_text_view_session::TextDocument;
use serde_json::Value;

use crate::Given;

/// So often it is asked what others wrote, while it is shown.
const AGAIN: Duration = Duration::from_secs(30);

type Answer = Result<Vec<Thread>, String>;

/// What is open between the rows of a text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Open {
    Thread(String),
    /// A new one for these bytes of the text.
    New(Range<usize>),
}

/// One open text.
#[derive(Default)]
pub(crate) struct Text {
    document: Weak<TextDocument>,
    revision: u64,
    was_unsaved: bool,
    pub remarks: TextRemarks,
    /// When the store answered last.
    read: Option<Instant>,
    running: Option<(Ask, Running<Answer>)>,
    waiting: VecDeque<Ask>,
    /// Why the last request did not work.
    pub problem: Option<String>,
    pub open: Option<Open>,
    /// Goes up when something else is open.
    pub opened: u64,
    /// Typed and not sent: under the id of a thread for an answer, of a remark for its new text, or under nothing for a
    /// new thread.
    pub drafts: HashMap<String, String>,
}

impl Text {
    pub fn set_open(&mut self, open: Option<Open>) {
        if self.open != open {
            self.open = open;
            self.opened += 1;
        }
    }

    /// The last line of what is open.
    pub fn open_line(&self, document: &TextDocument) -> Option<usize> {
        let end = match self.open.as_ref()? {
            Open::Thread(id) => self.remarks.thread(id)?.range.end,
            Open::New(range) => range.end,
        };
        let text = document.text().0;
        text.byte_to_line(end.min(text.len_bytes()))
    }

    pub fn is_busy(&self) -> bool {
        self.running.as_ref().is_some_and(|(ask, _)| *ask != Ask::List)
    }

    pub fn ask(&mut self, ask: Ask) {
        self.problem = None;
        self.waiting.push_back(ask);
    }

    /// Something was typed in what is open, and not sent.
    pub fn has_draft(&self) -> bool {
        let typed = |id: &str| self.drafts.get(id).is_some_and(|draft| !draft.trim().is_empty());
        match &self.open {
            None => false,
            Some(Open::New(_)) => typed(""),
            Some(Open::Thread(id)) => {
                let thread = self.remarks.thread(id);
                typed(id) || thread.is_some_and(|open| open.thread.remarks.iter().any(|remark| typed(&remark.id)))
            }
        }
    }

    /// The store did what was asked and has `threads` now.
    fn done(&mut self, ask: Ask, threads: Vec<Thread>, text: &str, choices: Choices) {
        let known: Vec<String> = self.remarks.threads().iter().map(|one| one.thread.id.clone()).collect();
        self.remarks.set(threads, text);
        self.read = Some(Instant::now());
        match ask {
            Ask::Begin { .. } => {
                self.drafts.remove("");
                let new = self.remarks.threads().iter().find(|one| !known.contains(&one.thread.id));
                let new = new.map(|one| Open::Thread(one.thread.id.clone()));
                if matches!(self.open, Some(Open::New(_))) {
                    self.set_open(new);
                }
            }
            Ask::Answer { thread, .. } => drop(self.drafts.remove(&thread)),
            Ask::Change { remark, .. } | Ask::TakeAway { remark } => drop(self.drafts.remove(&remark)),
            Ask::Resolve { thread, resolved: true } if choices.close_when_resolved => {
                if self.open == Some(Open::Thread(thread)) {
                    self.set_open(None);
                }
            }
            _ => {}
        }
        if matches!(&self.open, Some(Open::Thread(id)) if self.remarks.thread(id).is_none()) {
            self.set_open(None);
        }
    }

    /// Follows the text and the store. True: what the store has came for the first time.
    fn follow(&mut self, document: &Arc<TextDocument>, choices: Choices, send: impl Fn(&Ask) -> Running<Answer>) -> bool {
        let whole = || document.text().0.to_string();
        if !std::ptr::eq(self.document.as_ptr(), Arc::as_ptr(document)) {
            self.document = Arc::downgrade(document);
            self.revision = document.revision();
            self.was_unsaved = document.is_unsaved();
            self.remarks.replaced(&whole());
        }
        let now = document.revision();
        if now != self.revision {
            match document.changes_since(self.revision) {
                Some(changes) => {
                    for change in changes {
                        self.remarks.follow(&change.edits);
                        if let Some(Open::New(range)) = &mut self.open {
                            *range = change.edits.iter().fold(range.clone(), |range, edit| edit.moved(&range));
                        }
                        self.revision = change.revision;
                    }
                }
                None => {
                    self.remarks.replaced(&whole());
                    self.revision = now;
                }
            }
        }
        let unsaved = document.is_unsaved();
        if std::mem::replace(&mut self.was_unsaved, unsaved) && !unsaved {
            let places = self.remarks.saved(&whole());
            if !places.is_empty() {
                self.waiting.push_back(Ask::Place(places));
            }
        }
        let mut is_first = false;
        if let Some(answer) = self.running.as_mut().and_then(|(_, running)| running.take()) {
            let ask = self.running.take().map_or(Ask::List, |(ask, _)| ask);
            match answer {
                Ok(threads) => {
                    is_first = self.read.is_none();
                    self.done(ask, threads, &whole(), choices);
                }
                // What others wrote can wait; the person hears of what was asked here.
                Err(why) => {
                    self.read = self.read.or_else(|| Some(Instant::now()));
                    self.problem = (ask != Ask::List).then_some(why);
                }
            }
        }
        if self.running.is_none() {
            let is_old = self.read.is_none_or(|read| read.elapsed() > AGAIN);
            if let Some(ask) = self.waiting.pop_front().or_else(|| is_old.then_some(Ask::List)) {
                let running = send(&ask);
                self.running = Some((ask, running));
            }
        }
        is_first
    }
}

/// Everything for the signed-in person and the open workspace.
pub(crate) struct Held {
    given: Given,
    /// The account and the workspace that all of it belongs to.
    owner: Option<(String, String)>,
    texts: HashMap<On, Text>,
    /// The person showed or hid the remarks until the window closes, whatever the settings say.
    pub shown: Option<bool>,
    /// Every thread of the workspace, once the list was shown.
    pub all: Option<Vec<Thread>>,
    all_read: Option<Instant>,
    all_running: Option<Running<Answer>>,
    all_problem: Option<String>,
    /// Names that changed and that the store does not know yet.
    moves: VecDeque<(String, String)>,
    moving: Option<Running<Result<(), String>>>,
    move_problem: Option<String>,
    /// A thread of the list that opens as soon as its text is shown.
    pub wanted: Option<(On, String)>,
    /// Wakes the list, which is not drawn while it is not shown.
    pub waker: Option<PartWaker>,
    /// The list is to come up by itself.
    pub shows_list: bool,
    showed_list: bool,
}

async fn answer(request: AuthenticatedRequest) -> Answer {
    let response = request.send().await?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    if status.is_success() {
        return threads(body);
    }
    Err(match (status.as_u16(), body["reason"].as_str()) {
        (_, Some(reason)) => reason.to_owned(),
        (403, _) => "You may not do that here.".to_owned(),
        (404, _) => "This remark is not there any more.".to_owned(),
        _ => format!("The backend answered {status}."),
    })
}

impl Held {
    pub fn new(given: Given) -> Self {
        Self {
            given,
            owner: None,
            texts: HashMap::new(),
            shown: None,
            all: None,
            all_read: None,
            all_running: None,
            all_problem: None,
            moves: VecDeque::new(),
            moving: None,
            move_problem: None,
            wanted: None,
            waker: None,
            shows_list: false,
            showed_list: false,
        }
    }

    pub fn choices(&self) -> Choices {
        (self.given.choices)()
    }

    pub fn is_visible(&self) -> bool {
        self.shown.unwrap_or_else(|| self.choices().visible)
    }

    pub fn is_signed_in(&self) -> bool {
        self.owner.is_some()
    }

    /// Nothing of another person or workspace stays.
    fn follow_owner(&mut self) {
        let account = self.given.backend.account().map(|account| account.account_id.clone());
        let owner = account.zip((self.given.workspace)());
        if owner != self.owner {
            self.owner = owner;
            for text in self.texts.values_mut() {
                // The pane has to hear that nothing is open.
                let opened = text.opened + 1;
                *text = Text { opened, ..Text::default() };
            }
            (self.all, self.all_read, self.all_running, self.all_problem) = (None, None, None, None);
            (self.wanted, self.shows_list, self.showed_list) = (None, false, false);
            self.moves.clear();
            (self.moving, self.move_problem) = (None, None);
        }
        self.send_moves();
        self.texts.retain(|_, text| text.document.as_ptr().is_null() || text.document.strong_count() > 0);
    }

    fn send(given: &Given, (path, body): (String, Value)) -> Running<Answer> {
        let request = given.backend.request_with(Method::POST, &path, |request| request.json(&body));
        given.backend.run(answer(request))
    }

    /// Before a drawing of this text.
    pub fn follow(&mut self, on: &On, document: &Arc<TextDocument>) {
        self.follow_owner();
        let Some((_, workspace)) = &self.owner else { return };
        let choices = (self.given.choices)();
        let text = self.texts.entry(on.clone()).or_default();
        let is_first = text.follow(document, choices, |ask| Self::send(&self.given, ask.request(workspace, on)));
        if let Some((_, thread)) = self.wanted.take_if(|(wanted, id)| wanted == on && text.remarks.thread(id).is_some()) {
            text.set_open(Some(Open::Thread(thread)));
        }
        if is_first {
            let some = text.remarks.threads();
            self.shows_list |= match choices.open_list {
                OpenList::Never => false,
                OpenList::EveryText => !some.is_empty(),
                OpenList::FirstText => !self.showed_list && !some.is_empty(),
                OpenList::FirstUnresolved => !self.showed_list && some.iter().any(|one| one.thread.resolved.is_none()),
            };
            self.showed_list |= self.shows_list;
            if let Some(waker) = self.waker.as_ref().filter(|_| self.shows_list) {
                waker.wake();
            }
        }
    }

    /// Before a drawing of the list.
    pub fn follow_all(&mut self) {
        self.follow_owner();
        let Some((_, workspace)) = &self.owner else { return };
        if let Some(answer) = self.all_running.as_mut().and_then(Running::take) {
            (self.all_running, self.all_read) = (None, Some(Instant::now()));
            match answer {
                Ok(threads) => (self.all, self.all_problem) = (Some(threads), None),
                Err(why) => self.all_problem = Some(why),
            }
        }
        if self.all_running.is_none() && self.all_read.is_none_or(|read| read.elapsed() > AGAIN) {
            self.all_running = Some(Self::send(&self.given, all(workspace)));
        }
    }

    /// A file or folder has another name.
    pub fn moved(&mut self, from: &str, to: &str) {
        self.follow_owner();
        if self.owner.is_some() {
            self.moves.push_back((from.to_owned(), to.to_owned()));
            self.send_moves();
        }
    }

    /// One after the other: a later name can be for the same file. After one that did not work the rest waits until the
    /// person tries again.
    fn send_moves(&mut self) {
        let Some((_, workspace)) = &self.owner else { return };
        if let Some(answer) = self.moving.as_mut().and_then(Running::take) {
            self.moving = None;
            match answer {
                Ok(()) => drop(self.moves.pop_front()),
                Err(why) => self.move_problem = Some(format!("Remarks did not go along with a renamed file. {why}")),
            }
            self.all_read = None;
        }
        if self.moving.is_some() || self.move_problem.is_some() {
            return;
        }
        if let Some((from, to)) = self.moves.front() {
            let (path, body) = moved(workspace, &On::file(from), to);
            let request = self.given.backend.request_with(Method::POST, &path, |request| request.json(&body));
            self.moving = Some(self.given.backend.run(async move {
                let status = request.send().await?.status();
                if status.is_success() { Ok(()) } else { Err(format!("The backend answered {status}.")) }
            }));
        }
    }

    /// Why the list is not as it should be.
    pub fn problem(&self) -> Option<&str> {
        self.move_problem.as_deref().or(self.all_problem.as_deref())
    }

    pub fn try_again(&mut self) {
        (self.move_problem, self.all_problem, self.all_read) = (None, None, None);
    }

    /// The list is asked for again at the next drawing.
    pub fn read_all_again(&mut self) {
        self.all_read = None;
    }

    pub fn text(&self, on: &On) -> Option<&Text> {
        self.texts.get(on)
    }

    pub fn text_mut(&mut self, on: &On) -> Option<&mut Text> {
        self.texts.get_mut(on)
    }

    pub fn text_of(&self, document: &Arc<TextDocument>) -> Option<(&On, &Text)> {
        self.texts.iter().find(|(_, text)| std::ptr::eq(text.document.as_ptr(), Arc::as_ptr(document)))
    }

    /// Something is asked of the store for this text, and the list is not up to date after it.
    pub fn ask(&mut self, on: &On, ask: Ask) {
        if let Some(text) = self.texts.get_mut(on) {
            text.ask(ask);
        }
        self.read_all_again();
    }

    /// Where a new thread for these bytes would stand.
    pub fn place(&self, on: &On, range: Range<usize>) -> Option<Place> {
        let document = self.texts.get(on)?.document.upgrade()?;
        let text = document.text().0.to_string();
        let range = range.start.min(text.len())..range.end.min(text.len());
        Some(TextRemarks::place(&text, range))
    }
}
