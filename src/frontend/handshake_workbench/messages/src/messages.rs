use std::collections::{BTreeSet, VecDeque};
use std::time::{Duration, Instant, SystemTime};

/// Older ones are dropped.
const MOST: usize = 200;
/// How many are in view at once; the others wait in the list.
const IN_VIEW: usize = 3;
const SHOWN_FOR: Duration = Duration::from_secs(10);

/// The lasting number of a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Weight {
    Info,
    Warning,
    Error,
}

/// Something to do about a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
    pub label: String,
    /// The command that it runs, by its lasting name.
    pub command: &'static str,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub id: Id,
    pub weight: Weight,
    /// The part of Handshake that says it, as the person knows it: "Git", "Terminal".
    pub from: String,
    pub text: String,
    pub buttons: Vec<Button>,
    /// For work that goes on: how far it is, from 0 to 1. Such a message stays in view.
    pub part: Option<f32>,
    /// When it was last said.
    pub at: SystemTime,
    /// How often the same was said in a row.
    pub times: u32,
    pub is_read: bool,
}

/// What the person does not want to see come up. It can still be read in the list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Quiet {
    /// Nothing comes up but errors.
    pub all: bool,
    /// Nothing comes up from these parts, errors neither.
    pub from: BTreeSet<String>,
}

#[derive(Debug, Default)]
pub struct Messages {
    /// The newest last.
    all: VecDeque<Message>,
    /// In view, with the moment when they go. `None`: when the person closes them.
    in_view: Vec<(Id, Option<Instant>)>,
    quiet: Quiet,
    last: u64,
}

impl Messages {
    pub fn set_quiet(&mut self, quiet: Quiet) {
        self.in_view.retain(|(id, _)| {
            self.all.iter().any(|message| message.id == *id && comes_up(&quiet, message.weight, &message.from))
        });
        self.quiet = quiet;
    }

    pub fn quiet(&self) -> &Quiet {
        &self.quiet
    }

    pub fn say(&mut self, weight: Weight, from: &str, text: impl Into<String>, buttons: Vec<Button>, now: Instant) -> Id {
        let text = text.into();
        let same = self.all.back_mut().filter(|last| {
            last.part.is_none() && last.weight == weight && last.from == from && last.text == text && last.buttons == buttons
        });
        let id = match same {
            Some(last) => {
                (last.times, last.at, last.is_read) = (last.times + 1, SystemTime::now(), false);
                last.id
            }
            None => self.keep(weight, from, text, buttons, None),
        };
        // What asks something, and an error, stays until the person closes it.
        let stays = weight == Weight::Error || self.get(id).is_some_and(|message| !message.buttons.is_empty());
        self.bring_up(id, (!stays).then(|| now + SHOWN_FOR));
        id
    }

    /// Begins a message about work that goes on.
    pub fn begin(&mut self, from: &str, text: impl Into<String>, buttons: Vec<Button>) -> Id {
        let id = self.keep(Weight::Info, from, text.into(), buttons, Some(0.0));
        self.bring_up(id, None);
        id
    }

    /// How far the work is, and what it does now.
    pub fn go_on(&mut self, id: Id, part: f32, text: Option<String>) {
        let Some(message) = self.all.iter_mut().find(|message| message.id == id && message.part.is_some()) else { return };
        message.part = Some(part.clamp(0.0, 1.0));
        if let Some(text) = text {
            message.text = text;
        }
    }

    /// The work ended.
    pub fn end(&mut self, id: Id, weight: Weight, text: impl Into<String>, buttons: Vec<Button>, now: Instant) {
        let Some(message) = self.all.iter_mut().find(|message| message.id == id) else { return };
        let stays = weight == Weight::Error || !buttons.is_empty();
        *message = Message { weight, text: text.into(), buttons, part: None, at: SystemTime::now(), is_read: false, ..message.clone() };
        self.in_view.retain(|(shown, _)| *shown != id);
        self.bring_up(id, (!stays).then(|| now + SHOWN_FOR));
    }

    fn keep(&mut self, weight: Weight, from: &str, text: String, buttons: Vec<Button>, part: Option<f32>) -> Id {
        self.last += 1;
        let (id, from, at) = (Id(self.last), from.to_owned(), SystemTime::now());
        self.all.push_back(Message { id, weight, from, text, buttons, part, at, times: 1, is_read: false });
        if self.all.len() > MOST {
            // Work that goes on is not forgotten.
            let oldest = self.all.iter().position(|message| message.part.is_none()).unwrap_or(0);
            if let Some(gone) = self.all.remove(oldest) {
                self.in_view.retain(|(shown, _)| *shown != gone.id);
            }
        }
        id
    }

    fn bring_up(&mut self, id: Id, until: Option<Instant>) {
        let comes = self.get(id).is_some_and(|message| comes_up(&self.quiet, message.weight, &message.from));
        if !comes {
            return;
        }
        self.in_view.retain(|(shown, _)| *shown != id);
        self.in_view.push((id, until));
    }

    pub fn get(&self, id: Id) -> Option<&Message> {
        self.all.iter().find(|message| message.id == id)
    }

    /// What is in view now, the newest first.
    pub fn in_view(&self) -> impl Iterator<Item = &Message> {
        self.in_view.iter().rev().filter_map(|(id, _)| self.get(*id)).take(IN_VIEW)
    }

    /// Takes away what was in view long enough. The answer is when to ask again.
    pub fn update(&mut self, now: Instant) -> Option<Instant> {
        self.in_view.retain(|(_, until)| until.is_none_or(|until| until > now));
        self.in_view.iter().filter_map(|(_, until)| *until).min()
    }

    /// The pointer or the keyboard is on it: it does not go away by itself any more.
    pub fn hold(&mut self, id: Id) {
        if let Some(shown) = self.in_view.iter_mut().find(|(shown, _)| *shown == id) {
            shown.1 = None;
        }
    }

    /// The person closed it. It stays in the list.
    pub fn close(&mut self, id: Id) {
        self.in_view.retain(|(shown, _)| *shown != id);
        self.read(id);
    }

    pub fn close_all(&mut self) {
        self.in_view.clear();
        self.read_all();
    }

    fn read(&mut self, id: Id) {
        if let Some(message) = self.all.iter_mut().find(|message| message.id == id) {
            message.is_read = true;
        }
    }

    pub fn read_all(&mut self) {
        self.all.iter_mut().for_each(|message| message.is_read = true);
    }

    pub fn unread(&self) -> usize {
        self.all.iter().filter(|message| !message.is_read).count()
    }

    /// To read again, the newest first.
    pub fn all(&self) -> impl Iterator<Item = &Message> {
        self.all.iter().rev()
    }

    /// Takes it out of the list as well. Work that goes on stays.
    pub fn forget(&mut self, id: Id) {
        self.all.retain(|message| message.id != id || message.part.is_some());
        self.in_view.retain(|(shown, _)| self.all.iter().any(|message| message.id == *shown));
    }

    pub fn forget_all(&mut self) {
        self.all.retain(|message| message.part.is_some());
        self.in_view.retain(|(shown, _)| self.all.iter().any(|message| message.id == *shown));
    }
}

fn comes_up(quiet: &Quiet, weight: Weight, from: &str) -> bool {
    !quiet.from.contains(from) && (!quiet.all || weight == Weight::Error)
}
