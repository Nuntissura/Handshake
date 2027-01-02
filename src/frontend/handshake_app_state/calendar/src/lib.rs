//! The calendar event of the day that the journal shows, and what was edited during it.
//!
//! The backend links an event to the note of a day, so nothing is asked before that note is open. A question belongs to
//! one workspace, day, opened note and time zone; when one of them changes, its answer no longer counts.

mod event;

use chrono::NaiveDate;
use handshake_app_state_newest::Newest;
use handshake_rich_editor_daily_notes::date_nav::DateNav;

pub use event::*;

/// Commands of the shared bus.
pub const CMD_FOCUS_CALENDAR_EVENT: &str = "loom.daily-note.focus-calendar-event";
pub const CMD_OPEN_DAILY_NOTE_FOR_DATE: &str = "loom.daily-note.open-for-date";
pub const CMD_OPEN_DOCUMENT: &str = "loom.activity.open-document";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityCorrelation {
    NoEvent,
    Spans(Vec<ActivitySpan>),
    Failed(CalendarReadFailure),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalendarProjectionState {
    Idle,
    WaitingForDailyNote,
    DailyNoteError,
    Loading,
    NoEvent,
    Event,
    Failed(CalendarReadFailure),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalendarReadFailure {
    EndpointUnavailable,
    RetryExhausted,
    InvalidResponse,
    RequestFailed,
}

impl CalendarReadFailure {
    pub fn event_message(&self) -> &'static str {
        match self {
            Self::EndpointUnavailable => "Calendar event not available — backend endpoint not exposed",
            Self::RetryExhausted => "Calendar event request failed after bounded retries",
            Self::InvalidResponse => "Calendar event response was invalid",
            Self::RequestFailed => "Calendar event request failed",
        }
    }

    pub fn activity_message(&self) -> &'static str {
        match self {
            Self::EndpointUnavailable => "Activity correlation not available — backend endpoint not exposed",
            Self::RetryExhausted => "Activity correlation request failed after bounded retries",
            Self::InvalidResponse => "Activity correlation response was invalid",
            Self::RequestFailed => "Activity correlation request failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarDay {
    pub nav: DateNav,
    pub event: Option<CalendarEvent>,
    pub projection: CalendarProjectionState,
    pub activity: ActivityCorrelation,
}

impl CalendarDay {
    pub fn new(nav: DateNav) -> Self {
        Self {
            nav,
            event: None,
            projection: CalendarProjectionState::Idle,
            activity: ActivityCorrelation::NoEvent,
        }
    }

    pub fn prepare_date(&mut self, date: NaiveDate) {
        self.nav.navigate_to(date);
        self.event = None;
        self.projection = CalendarProjectionState::WaitingForDailyNote;
        self.activity = ActivityCorrelation::NoEvent;
    }

    fn begin_calendar_load(&mut self, date: NaiveDate) {
        self.nav.navigate_to(date);
        self.event = None;
        self.projection = CalendarProjectionState::Loading;
        self.activity = ActivityCorrelation::NoEvent;
    }

    fn set_daily_note_error(&mut self) {
        self.event = None;
        self.projection = CalendarProjectionState::DailyNoteError;
        self.activity = ActivityCorrelation::NoEvent;
    }

    fn set_no_event(&mut self) {
        self.event = None;
        self.projection = CalendarProjectionState::NoEvent;
        self.activity = ActivityCorrelation::NoEvent;
    }

    fn set_calendar_failure(&mut self, failure: CalendarReadFailure) {
        self.event = None;
        self.projection = CalendarProjectionState::Failed(failure.clone());
        self.activity = ActivityCorrelation::Failed(failure);
    }

    fn set_activity_failure(&mut self, event: CalendarEvent, failure: CalendarReadFailure) {
        self.event = Some(event);
        self.projection = CalendarProjectionState::Event;
        self.activity = ActivityCorrelation::Failed(failure);
    }

    fn set_event_with_spans(&mut self, event: CalendarEvent, spans: Vec<ActivitySpan>) {
        self.event = Some(event);
        self.projection = CalendarProjectionState::Event;
        self.activity = ActivityCorrelation::Spans(spans);
    }
}

/// The note of the day, as far as it is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DayNote {
    Waiting,
    Failed,
    /// `opened` changes when the same note is opened again.
    Open { document: DocId, opened: u64 },
}

#[derive(Debug, Clone)]
pub struct Inputs<'a> {
    pub workspace: &'a str,
    /// In which the days are shown, by its IANA name.
    pub zone: &'a str,
    pub note: DayNote,
}

/// For the event of this day and what was edited during it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub number: u64,
    pub workspace: String,
    pub date: NaiveDate,
    pub zone: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub event: CalendarEvent,
    pub spans: Result<Vec<ActivitySpan>, CalendarReadFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub number: u64,
    pub result: Result<Option<Found>, CalendarReadFailure>,
}

/// What the day learned, for the record of what happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum News {
    Bound { date: NaiveDate, document: DocId, event_id: String },
    Edited { event_id: String, span_id: String, documents: Vec<String> },
}

/// Nothing here waits for time. The next update is due when an input changes or an answer comes.
#[derive(Debug, Default)]
pub struct Update {
    pub ask: Option<Ask>,
    pub news: Vec<News>,
    pub changed: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Key {
    workspace: String,
    date: NaiveDate,
    zone: String,
    document: DocId,
    opened: u64,
}

/// The question that belongs to the day that is shown.
#[derive(Debug, Default)]
pub struct Calendar {
    key: Option<Key>,
    asked: Newest<()>,
}

impl Calendar {
    /// Ask again, also when nothing changed.
    pub fn forget(&mut self) {
        self.key = None;
        self.asked.clear();
    }

    pub fn show(&mut self, day: &mut CalendarDay, date: NaiveDate) {
        self.forget();
        day.prepare_date(date);
    }

    pub fn update(&mut self, day: &mut CalendarDay, inputs: Inputs, answers: Vec<Answer>) -> Update {
        let before = (day.projection.clone(), day.event.clone(), day.activity.clone());
        let mut update = Update::default();
        let date = day.nav.current;
        match inputs.note {
            DayNote::Waiting => {
                if day.projection != CalendarProjectionState::WaitingForDailyNote {
                    self.show(day, date);
                }
            }
            DayNote::Failed => {
                self.forget();
                day.set_daily_note_error();
            }
            DayNote::Open { document, opened } => {
                let key = Key {
                    workspace: inputs.workspace.to_owned(),
                    date,
                    zone: inputs.zone.to_owned(),
                    document,
                    opened,
                };
                if self.key.as_ref() != Some(&key) {
                    self.asked.clear();
                    day.begin_calendar_load(date);
                    update.ask = Some(Ask {
                        number: self.asked.ask((), ()),
                        workspace: key.workspace.clone(),
                        date,
                        zone: key.zone.clone(),
                    });
                    self.key = Some(key);
                }
            }
        }
        for answer in answers {
            if self.asked.answered(answer.number).is_some() {
                self.take(day, answer.result, &mut update.news);
            }
        }
        update.changed = before != (day.projection.clone(), day.event.clone(), day.activity.clone());
        update
    }

    fn take(&self, day: &mut CalendarDay, result: Result<Option<Found>, CalendarReadFailure>, news: &mut Vec<News>) {
        let Found { mut event, spans } = match result {
            Ok(Some(found)) => found,
            Ok(None) => return day.set_no_event(),
            Err(failure) => return day.set_calendar_failure(failure),
        };
        let Some(key) = &self.key else { return };
        // An event over several days carries the note of its first day. Here it belongs to the day that is shown.
        event.daily_note_doc_id = Some(key.document.clone());
        news.push(News::Bound { date: key.date, document: key.document.clone(), event_id: event.id.clone() });
        match spans {
            Ok(spans) => {
                for span in &spans {
                    let ids = span.edited_doc_ids.iter().map(|id| id.0.clone());
                    let documents = ids.filter(|id| !id.trim().is_empty()).collect::<Vec<_>>();
                    if !documents.is_empty() {
                        let (event_id, span_id) = (event.id.clone(), span.span_id.clone());
                        news.push(News::Edited { event_id, span_id, documents });
                    }
                }
                day.set_event_with_spans(event, spans);
            }
            Err(failure) => day.set_activity_failure(event, failure),
        }
    }
}
