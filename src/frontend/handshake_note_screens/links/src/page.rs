//! The links to and from the note in front. The list follows that note, or stays with one.

use std::cmp::Reverse;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use handshake_note_interface::{Acted, AllNotes, NoteId};
use handshake_note_links::{LinkMentions, LinkedNotes, Mention};
use handshake_note_media::USES;
use handshake_note_place::target;
use handshake_page_view::{Act, Actor, Block, Choice, Command, Look, Page, Row, Wish, Words};
use handshake_shell_part::OpenTarget;
use handshake_search_rows::{button, field, list, many, toggle};
use serde_json::Value;

use crate::desk::{why, Desk};
use crate::gather::{gather, gather_uses, Group, Question, SECTIONS};
use crate::rows::{rows, At, View, FOLD, LINK, SECTION};
use crate::ID;

const FILTER: &str = "note-links.filter";
const SORT: &str = "note-links.sort";
const STAY: &str = "note-links.stay";
const MORE: &str = "note-links.more";
const FOLD_ALL: &str = "note-links.fold-all";
const BACK: &str = "note-links.take-back";
const LIST: &str = "note-links.list";

/// So often it is asked whether notes changed, while the lists are in view.
const EVERY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Title,
    TitleBack,
    ChangedLast,
    ChangedFirst,
    MadeLast,
    MadeFirst,
}

const SORTS: [(Sort, &str); 6] = [
    (Sort::Title, "Title, A to Z"),
    (Sort::TitleBack, "Title, Z to A"),
    (Sort::ChangedLast, "Changed, newest first"),
    (Sort::ChangedFirst, "Changed, oldest first"),
    (Sort::MadeLast, "Made, newest first"),
    (Sort::MadeFirst, "Made, oldest first"),
];

/// What the lists are about.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Subject {
    Note(NoteId),
    /// A file of Notes Media, by its name.
    File(String),
}

/// What the lists were made from. With another one they are made anew.
#[derive(Clone, PartialEq, Eq)]
struct Made {
    subject: Subject,
    /// The revision of its open text.
    text: Option<u64>,
    /// The revision of all notes.
    notes: u64,
    excluded: Vec<String>,
}

enum Came {
    /// None: nothing changed.
    Lists(Subject, Result<Option<(Made, Vec<Group>)>, String>),
    /// What was done, and whether it can be taken back.
    Done(Result<Acted, String>, bool),
}

/// What an action did, and what it left as it was.
pub(crate) fn told(what: String, acted: &Acted) -> Words {
    let left = acted.left.iter().map(|left| format!(" {}: {}", left.name, left.reason));
    Words::new(what + &left.collect::<String>(), if acted.left.is_empty() { Look::Good } else { Look::Bad })
}

pub(crate) struct LinksPage {
    desk: Desk,
    /// With its title.
    subject: Option<(Subject, String)>,
    stays: bool,
    made: Option<Made>,
    groups: Vec<Group>,
    sort: Sort,
    view: View,
    rows: Rc<Vec<Row>>,
    at: Vec<At>,
    came: (mpsc::Sender<Came>, mpsc::Receiver<Came>),
    /// An answer is on its way.
    is_asking: bool,
    due: Instant,
    problem: Option<String>,
    said: Option<Words>,
    /// The last action, to take it back.
    action: Option<String>,
    wishes: Vec<Wish>,
}

impl LinksPage {
    pub fn new(desk: Desk) -> Self {
        Self {
            desk,
            subject: None,
            stays: false,
            made: None,
            groups: Vec::new(),
            sort: Sort::Title,
            view: View::default(),
            rows: Rc::default(),
            at: Vec::new(),
            came: mpsc::channel(),
            is_asking: false,
            due: Instant::now(),
            problem: None,
            said: None,
            action: None,
            wishes: Vec::new(),
        }
    }

    fn about(&mut self, subject: Option<(Subject, String)>) {
        let is_same = subject.as_ref().map(|subject| &subject.0) == self.subject.as_ref().map(|subject| &subject.0);
        self.subject = subject;
        if !is_same {
            (self.made, self.problem, self.said) = (None, None, None);
            self.groups.clear();
            self.due = Instant::now();
            self.list();
        }
    }

    fn ask(&mut self) {
        let (Some((subject, _)), Some(notes)) = (self.subject.clone(), self.desk.notes()) else { return };
        self.due = Instant::now() + EVERY;
        let open = self.desk.given().in_front.note().filter(|front| subject == Subject::Note(front.id.clone())).map(|front| front.document.text());
        let excluded = (self.desk.given().choices)().excluded;
        let before = self.made.clone();
        let asked = self.desk.work(&self.came.0, move || {
            let (text, revision) = open.unzip();
            let look = || {
                let all = notes.client.revision().map_err(why)?;
                let made = Made { subject: subject.clone(), text: revision, notes: all, excluded: excluded.clone() };
                if before.as_ref() == Some(&made) {
                    return Ok(None);
                }
                let groups = match &subject {
                    Subject::Note(note) => {
                        gather(&notes, Question { note: note.clone(), text: text.map(|text| text.to_string()), excluded })
                    }
                    Subject::File(name) => gather_uses(&notes, name),
                };
                groups.map(|groups| Some((made, groups)))
            };
            let lists = look();
            Came::Lists(subject, lists)
        });
        match asked {
            Ok(()) => self.is_asking = true,
            Err(why) => self.problem = Some(why),
        }
    }

    fn list(&mut self) {
        let title = |group: &Group| (group.title.to_lowercase(), group.folder.to_lowercase());
        match self.sort {
            Sort::Title => self.groups.sort_by_cached_key(title),
            Sort::TitleBack => self.groups.sort_by_cached_key(|group| Reverse(title(group))),
            Sort::ChangedLast => self.groups.sort_by_key(|group| Reverse(group.changed_at)),
            Sort::ChangedFirst => self.groups.sort_by_key(|group| group.changed_at),
            Sort::MadeLast => self.groups.sort_by_key(|group| Reverse(group.made_at)),
            Sort::MadeFirst => self.groups.sort_by_key(|group| group.made_at),
        }
        let is_file = matches!(self.subject, Some((Subject::File(_), _)));
        let (rows, at) = rows(&self.groups, &self.view, is_file);
        (self.rows, self.at) = (Rc::new(rows), at);
    }

    fn take(&mut self, came: Came) {
        match came {
            Came::Lists(about, lists) => {
                self.is_asking = false;
                if self.subject.as_ref().is_none_or(|subject| subject.0 != about) {
                    self.due = Instant::now();
                    return;
                }
                match lists {
                    Ok(None) => self.problem = None,
                    Ok(Some((made, groups))) => {
                        (self.made, self.groups, self.problem) = (Some(made), groups, None);
                        self.list();
                    }
                    Err(why) => self.problem = Some(why),
                }
            }
            Came::Done(Ok(acted), is_link) => {
                self.due = Instant::now();
                let what = many(acted.places, "place", "places");
                let what = if is_link { format!("{what} linked.") } else { format!("Taken back in {what}.") };
                self.said = Some(told(what, &acted));
                self.action = Some(acted.action).filter(|_| is_link && acted.places > 0);
            }
            Came::Done(Err(why), _) => self.said = Some(Words::new(why, Look::Bad)),
        }
    }

    fn link(&mut self, to: NoteId, mention: Mention) -> Result<(), String> {
        let notes = self.desk.notes().ok_or("Sign in and open a workspace first.")?;
        let which = LinkMentions { mentions: vec![mention], style: (self.desk.given().choices)().style };
        self.desk.work(&self.came.0, move || Came::Done(notes.client.link_mentions(&to, &which).map_err(why), true))
    }

    fn press(&mut self, id: &str) -> Result<(), String> {
        match id {
            STAY => {
                self.stays = !self.stays;
                self.due = Instant::now();
            }
            MORE => self.view.more_context = !self.view.more_context,
            FOLD_ALL => {
                self.view.fold_all = !self.view.fold_all;
                self.view.otherwise.clear();
            }
            BACK => {
                let notes = self.desk.notes().ok_or("Sign in and open a workspace first.")?;
                if let Some(action) = self.action.take() {
                    let back = move || Came::Done(notes.client.take_back(&action).map_err(why), false);
                    self.desk.work(&self.came.0, back)?;
                }
            }
            _ => {
                if let Some(section) = id.strip_prefix(SECTION).and_then(|number| SECTIONS.get(number.parse::<usize>().ok()?)) {
                    if !self.view.folded_sections.remove(&section.0) {
                        self.view.folded_sections.insert(section.0);
                    }
                } else if let Some(group) = id.strip_prefix(FOLD).and_then(|number| self.groups.get(number.parse::<usize>().ok()?)) {
                    let key = group.key();
                    if !self.view.otherwise.remove(&key) {
                        self.view.otherwise.insert(key);
                    }
                } else if let Some((group, place)) = id.strip_prefix(LINK).and_then(|at| at.split_once('.')) {
                    let (Ok(group), Ok(place)) = (group.parse::<usize>(), place.parse::<usize>()) else { return Ok(()) };
                    let Some((Subject::Note(subject), _)) = &self.subject else { return Ok(()) };
                    let mention = self.groups.get(group).and_then(|group| group.mention(place, subject));
                    return mention.map_or(Ok(()), |(to, mention)| self.link(to, mention));
                }
            }
        }
        self.list();
        Ok(())
    }
}

impl Page for LinksPage {
    fn update(&mut self) {
        while let Ok(came) = self.came.1.try_recv() {
            self.take(came);
        }
        if self.desk.notes().is_none() {
            self.about(None);
            self.stays = false;
            return;
        }
        if !self.stays || self.subject.is_none() {
            let front = self.desk.given().in_front.note().map(|front| (Subject::Note(front.id), front.title));
            // While another part is in front the lists stay with the note that was there.
            if front.is_some() {
                self.about(front);
            }
        }
        if !self.is_asking && self.due <= Instant::now() {
            self.ask();
        }
    }

    fn again(&self) -> Option<Duration> {
        (self.subject.is_some() && !self.is_asking).then(|| self.due.saturating_duration_since(Instant::now()))
    }

    fn blocks(&self) -> Vec<Block> {
        let Some((_, title)) = &self.subject else {
            let text = "Open a note to see what links to it.";
            return vec![Block::Text(Words::new(text, Look::Quiet))];
        };
        let mut buttons = vec![
            toggle(STAY, "Stay", "Keep these lists when another note is opened", self.stays),
            toggle(MORE, "More context", "Show more of the text around each place", self.view.more_context),
            toggle(FOLD_ALL, "Fold all", "Fold the places of all notes", self.view.fold_all),
        ];
        if self.action.is_some() {
            buttons.push(button(BACK, "Take back", None));
        }
        let state = match (&self.problem, &self.said, &self.made) {
            (Some(why), ..) => Words::new(why.clone(), Look::Bad),
            (None, Some(said), _) => said.clone(),
            (None, None, None) => Words::new("Looking for links.", Look::Busy),
            (None, None, Some(_)) => Words::new("", Look::Quiet),
        };
        vec![
            Block::Heading(Words::new(title.clone(), Look::Strong)),
            field(FILTER, "Filter", &self.view.filter, "Words in the title or the text"),
            Block::Buttons(buttons),
            Block::Choice(Choice {
                id: SORT.to_owned(),
                name: "Order".to_owned(),
                options: SORTS.iter().map(|(_, name)| (*name).to_owned()).collect(),
                chosen: SORTS.iter().position(|(sort, _)| *sort == self.sort).unwrap_or(0),
            }),
            Block::Message { id: "note-links.state".to_owned(), words: state },
            list(LIST, "Links", Rc::clone(&self.rows), None, 0),
        ]
    }

    fn act(&mut self, act: Act, _by: Actor) -> Result<(), String> {
        match act {
            Act::Press(id) => return self.press(&id),
            Act::Type(id, text) if id == FILTER => self.view.filter = text,
            Act::Choose(id, number) if id == SORT => self.sort = SORTS.get(number).map_or(self.sort, |(sort, _)| *sort),
            Act::Pick(id, row) if id == LIST => {
                let place = match self.at.get(row) {
                    Some(At::Group(group)) => self.groups[*group].note.as_ref().map(|note| target(&note.0, None)),
                    Some(At::Place(group, place)) => {
                        let group = &self.groups[*group];
                        Some(target(&group.inside.0, Some(&group.places[*place].range)))
                    }
                    Some(At::Section) | None => None,
                };
                self.wishes.extend(place.map(Wish::Open));
                return Ok(());
            }
            _ => return Ok(()),
        }
        self.list();
        Ok(())
    }

    fn wishes(&mut self) -> Vec<Wish> {
        // Also those of links that were followed in a note: this is asked after every wake of the window.
        let led = self.desk.take_led().into_iter().map(Wish::Open);
        std::mem::take(&mut self.wishes).into_iter().chain(led).collect()
    }

    fn carries(&self, _list: &str, row: usize) -> Option<OpenTarget> {
        match self.at.get(row)? {
            At::Section => None,
            At::Group(group) => Some(target(&self.groups[*group].note.as_ref()?.0, None)),
            At::Place(group, _) => Some(target(&self.groups[*group].inside.0, None)),
        }
    }

    fn runs(&self) -> &[&'static str] {
        &["show_note_links"]
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        let is_it = command.name == "show_note_links";
        if is_it {
            self.wishes.push(Wish::Show(ID));
        }
        is_it
    }

    /// The notes that use a file of Notes Media. The list stays while the person opens one after the other.
    fn open(&mut self, target: &OpenTarget, _by: Actor) -> bool {
        let OpenTarget::Record { kind, id } = target else { return false };
        if kind != USES {
            return false;
        }
        self.about(Some((Subject::File(id.clone()), id.clone())));
        self.stays = true;
        self.wishes.push(Wish::Show(ID));
        true
    }

    fn person_left(&mut self) {
        *self = Self::new(self.desk.clone());
    }
}
