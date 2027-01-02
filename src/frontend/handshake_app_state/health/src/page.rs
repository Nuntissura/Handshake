use handshake_app_state_background::Health;
use serde::Serialize;
use serde_json::Value;

use crate::log::{time, Log};
use crate::watching::{lines, Watching};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Good,
    Bad,
    Unknown,
}

/// One thing that is well or not, and what a person can do about it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Line {
    pub name: &'static str,
    pub state: State,
    pub text: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advice: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Wrong {
    Missing,
    Damaged,
    TooOld,
}

/// A program that is not in order, with the fields of `handshake_dependencies::ItemState`, which holds no path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Program {
    pub id: &'static str,
    pub name: &'static str,
    /// What does not work without it.
    pub needed_for: &'static [String],
    /// Comes with the first installation. One that does not may well be missing.
    pub expected: bool,
    pub wrong: Wrong,
    pub advice: Option<&'static str>,
}

/// Something that happened, without what it was about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Event {
    pub time: String,
    pub kind: String,
    /// A person, a model or the app itself.
    pub by: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Recent {
    pub events: Vec<Event>,
    /// Events without a readable time, kind and actor.
    pub not_shown: usize,
}

impl Recent {
    /// From the answer of `GET /flight_recorder`. Of each event only its time, kind and actor are taken.
    pub fn read(answer: &Value) -> Self {
        let mut recent = Self::default();
        for event in answer.as_array().into_iter().flatten() {
            let field = |name: &str| event.get(name).and_then(Value::as_str);
            match (field("timestamp").and_then(time), field("event_type").and_then(word), field("actor").and_then(word)) {
                (Some(time), Some(kind), Some(by)) => recent.events.push(Event { time, kind, by }),
                _ => recent.not_shown += 1,
            }
        }
        recent
    }
}

/// A fixed word of the recorder: letters with `_`, `.` or `-`. A name, a sentence or a key does not fit.
fn word(text: &str) -> Option<String> {
    let fits = (1..=64).contains(&text.len()) && text.chars().all(|c| c.is_ascii_alphabetic() || "_.-".contains(c));
    fits.then(|| text.to_owned())
}

pub struct Input<'a> {
    pub health: &'a Health,
    /// Every program that is not in order; `None` while that is not known.
    pub programs: Option<Vec<Program>>,
    /// `None` while they were not read, or could not be.
    pub recent: Option<Recent>,
    pub log: Option<Log>,
    /// `None` while the window has not looked.
    pub watching: Option<Watching>,
}

/// The whole page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Page {
    pub lines: Vec<Line>,
    pub migration: Option<i64>,
    pub programs: Vec<Program>,
    pub recent: Option<Recent>,
    pub log: Option<Log>,
}

impl Page {
    pub fn new(input: Input) -> Self {
        let (backend, database, migration) = match input.health {
            Health::Unknown => (unknown("Backend"), unknown("Database"), None),
            // The reason can name an address, so it is not taken over.
            Health::Failed(_) => (
                bad(
                    "Backend",
                    "does not answer",
                    "Wait a moment. If it stays so, save your work, close Handshake and start it again.",
                ),
                unknown("Database"),
                None,
            ),
            Health::Answers(info) if info.database == "ok" => {
                (good("Backend", "answers"), good("Database", "answers"), info.migration)
            }
            Health::Answers(info) => (
                good("Backend", "answers"),
                bad("Database", "does not answer", "Check that the disk is not full, then start Handshake again."),
                info.migration,
            ),
        };
        let programs: Option<Vec<Program>> = input.programs.map(|programs| {
            programs.into_iter().filter(|program| program.expected || program.wrong != Wrong::Missing).collect()
        });
        let line = match &programs {
            None => unknown("Programs"),
            Some(programs) if programs.is_empty() => good("Programs", "all there"),
            Some(_) => bad("Programs", "not all in order", "The list below says which ones and what to do."),
        };
        let mut all = vec![backend, database, line];
        all.extend(lines(input.watching));
        Self {
            lines: all,
            migration,
            programs: programs.unwrap_or_default(),
            recent: input.recent,
            log: input.log,
        }
    }

    pub fn healthy(&self) -> bool {
        self.lines.iter().all(|line| line.state == State::Good)
    }
}

pub(crate) fn good(name: &'static str, text: &'static str) -> Line {
    Line { name, state: State::Good, text, advice: None }
}

pub(crate) fn bad(name: &'static str, text: &'static str, advice: &'static str) -> Line {
    Line { name, state: State::Bad, text, advice: Some(advice) }
}

pub(crate) fn unknown(name: &'static str) -> Line {
    Line { name, state: State::Unknown, text: "not known yet", advice: None }
}
