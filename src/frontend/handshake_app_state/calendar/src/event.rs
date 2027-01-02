//! Calendar events in the words of the backend, and on which days they fall.

use chrono::{DateTime, LocalResult, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DocId(pub String);

impl DocId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DocId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for DocId {
    fn from(s: String) -> Self {
        DocId(s)
    }
}

impl From<&str> for DocId {
    fn from(s: &str) -> Self {
        DocId(s.to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub temporal: CalendarEventTemporal,
    #[serde(default)]
    pub daily_note_doc_id: Option<DocId>,
    /// Filled in by who asked: the zone in which the days are shown.
    #[serde(skip)]
    pub view_tzid: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CalendarEventTemporal {
    Timed {
        start_utc: DateTime<Utc>,
        end_utc: DateTime<Utc>,
        start_local: String,
        end_local: String,
        tzid: String,
        was_floating: bool,
        #[serde(default)]
        normalization_note: Option<CalendarNormalizationNote>,
    },
    AllDay {
        start_date: NaiveDate,
        end_date_exclusive: NaiveDate,
        tzid: String,
    },
    LegacyIncomplete {
        start_utc: DateTime<Utc>,
        end_utc: DateTime<Utc>,
        tzid: String,
        all_day: bool,
        recovery: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarNormalizationNote {
    #[serde(default)]
    pub boundaries: Vec<CalendarBoundaryNormalization>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarBoundaryNormalization {
    pub boundary: String,
    pub original_local: String,
    pub resolution: CalendarDstResolution,
    pub resolved_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalendarDstResolution {
    EarlierOffset,
    LaterOffset,
}

impl CalendarNormalizationNote {
    fn operator_summary(&self) -> String {
        self.boundaries
            .iter()
            .map(|boundary| {
                let resolution = match boundary.resolution {
                    CalendarDstResolution::EarlierOffset => "earlier offset",
                    CalendarDstResolution::LaterOffset => "later offset",
                };
                format!(
                    "{} {} => {} ({})",
                    boundary.boundary,
                    boundary.original_local,
                    resolution,
                    boundary.resolved_utc.to_rfc3339()
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// From midnight to midnight. `None` for an unknown zone.
pub fn day_in_utc(
    date: NaiveDate,
    view_tzid: &str,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let end_date = date.succ_opt()?;
    Some((
        start_of_day(date, view_tzid)?,
        start_of_day(end_date, view_tzid)?,
    ))
}

fn start_of_day(date: NaiveDate, view_tzid: &str) -> Option<DateTime<Utc>> {
    let tz: Tz = view_tzid
        .parse()
        .ok()?;
    let midnight = date
        .and_hms_opt(0, 0, 0)
        ?;
    for minute in 0..=(24 * 60) {
        let Some(candidate) = midnight.checked_add_signed(chrono::Duration::minutes(minute)) else {
            break;
        };
        match tz.from_local_datetime(&candidate) {
            LocalResult::Single(value) => return Some(value.with_timezone(&Utc)),
            LocalResult::Ambiguous(first, second) => {
                return Some(std::cmp::min(
                    first.with_timezone(&Utc),
                    second.with_timezone(&Utc),
                ))
            }
            LocalResult::None => {}
        }
    }
    None
}

impl CalendarEvent {
    pub fn contains_date(&self, date: NaiveDate) -> bool {
        match &self.temporal {
            CalendarEventTemporal::AllDay {
                start_date,
                end_date_exclusive,
                ..
            } => date >= *start_date && date < *end_date_exclusive,
            CalendarEventTemporal::Timed {
                start_utc, end_utc, ..
            } => day_in_utc(date, &self.view_tzid)
                .map(|(day_start, day_end)| *start_utc < day_end && *end_utc > day_start)
                .unwrap_or(false),
            CalendarEventTemporal::LegacyIncomplete {
                start_utc, end_utc, ..
            } => day_in_utc(date, &self.view_tzid)
                .map(|(day_start, day_end)| *start_utc < day_end && *end_utc > day_start)
                .unwrap_or(false),
        }
    }

    pub fn is_all_day(&self) -> bool {
        matches!(&self.temporal, CalendarEventTemporal::AllDay { .. })
    }

    pub fn is_legacy_incomplete(&self) -> bool {
        matches!(
            &self.temporal,
            CalendarEventTemporal::LegacyIncomplete { .. }
        )
    }

    pub fn has_dst_normalization(&self) -> bool {
        matches!(
            &self.temporal,
            CalendarEventTemporal::Timed {
                normalization_note: Some(note),
                ..
            } if !note.boundaries.is_empty()
        )
    }

    pub fn temporal_summary(&self) -> String {
        match &self.temporal {
            CalendarEventTemporal::Timed {
                start_utc,
                end_utc,
                start_local,
                end_local,
                tzid,
                was_floating,
                normalization_note,
            } => format!(
                "Timed\nStart local: {start_local}\nEnd local: {end_local}\nTimezone: {tzid}\nStart UTC: {}\nEnd UTC: {}\nWas floating: {was_floating}\nDST normalization: {}",
                start_utc.to_rfc3339(),
                end_utc.to_rfc3339(),
                normalization_note
                    .as_ref()
                    .map(CalendarNormalizationNote::operator_summary)
                    .filter(|summary| !summary.is_empty())
                    .unwrap_or_else(|| "none".to_owned())
            ),
            CalendarEventTemporal::AllDay {
                start_date,
                end_date_exclusive,
                tzid,
            } => format!(
                "All day\nStart date: {start_date}\nEnd date (exclusive): {end_date_exclusive}\nTimezone: {tzid}"
            ),
            CalendarEventTemporal::LegacyIncomplete {
                start_utc,
                end_utc,
                tzid,
                all_day,
                recovery,
            } => format!(
                "Legacy temporal data incomplete\nUTC fallback: {} – {}\nTimezone: {tzid}\nWas all-day: {all_day}\nRecovery: {recovery}",
                start_utc.to_rfc3339(),
                end_utc.to_rfc3339(),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ActivitySpan {
    pub span_id: String,
    #[serde(default)]
    pub calendar_event_id: Option<String>,
    pub started_utc: DateTime<Utc>,
    pub ended_utc: Option<DateTime<Utc>>,
    #[serde(default)]
    pub edited_doc_ids: Vec<DocId>,
}

/// An event for whole days goes before one with hours.
pub fn pick_event_for_date(events: &[CalendarEvent], date: NaiveDate) -> Option<CalendarEvent> {
    if let Some(all_day) = events
        .iter()
        .find(|e| e.is_all_day() && e.contains_date(date))
    {
        return Some(all_day.clone());
    }
    events.iter().find(|e| e.contains_date(date)).cloned()
}
