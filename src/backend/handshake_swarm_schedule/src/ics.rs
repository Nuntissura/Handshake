use chrono::{DateTime, Utc};
use icalendar::{Calendar, Component, Event, EventLike};

use super::driver::SwarmSchedule;

/// Export schedules as an RFC-5545 ICS calendar so the operator can subscribe in
/// any calendar app (CalDAV / Google / Apple) -- no calendar server needed. Each
/// schedule becomes a `VEVENT` whose description carries the cron + action and an
/// `X-HANDSHAKE-CRON` property carries the raw expression; `DTSTART` is set to
/// `generated_at` (injected so the export is deterministic).
pub fn schedules_to_ics(schedules: &[SwarmSchedule], generated_at: DateTime<Utc>) -> String {
    let mut calendar = Calendar::new();
    for schedule in schedules {
        let event = Event::new()
            .uid(&format!("handshake-swarm-{}@handshake", schedule.id))
            .summary(&schedule.summary)
            .description(&format!(
                "{}\ncron: {} (UTC)",
                schedule.action.human(),
                schedule.cron
            ))
            .add_property("X-HANDSHAKE-CRON", &schedule.cron)
            .starts(generated_at)
            .done();
        calendar.push(event);
    }
    calendar.to_string()
}
