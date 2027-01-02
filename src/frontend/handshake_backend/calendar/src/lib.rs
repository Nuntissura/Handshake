//! Reads the calendar event of a day and what was edited during it.

use std::sync::Arc;
use std::time::Duration;

use handshake_app_state_calendar::{
    day_in_utc, pick_event_for_date, ActivitySpan, Answer, Ask, CalendarEvent, CalendarReadFailure as Failure, Found,
};
use handshake_app_state_session::AuthenticatedContext;
use handshake_backend_connection::{shared_client, AuthenticatedRequest};
use reqwest::StatusCode;
use serde::de::DeserializeOwned;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const ATTEMPTS: u32 = 3;

pub struct CalendarBackend {
    address: String,
    account: Option<Arc<AuthenticatedContext>>,
}

impl CalendarBackend {
    pub fn new(address: impl Into<String>, account: Option<Arc<AuthenticatedContext>>) -> Self {
        Self { address: address.into(), account }
    }

    pub async fn ask(&self, ask: Ask) -> Answer {
        Answer { number: ask.number, result: self.day(&ask).await }
    }

    async fn day(&self, ask: &Ask) -> Result<Option<Found>, Failure> {
        let next = ask.date.succ_opt().ok_or(Failure::RequestFailed)?;
        let (from, to) = day_in_utc(ask.date, &ask.zone).ok_or(Failure::RequestFailed)?;
        let moment = |moment: chrono::DateTime<chrono::Utc>| moment.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let query = [
            ("from_date", ask.date.to_string()),
            ("to_date_exclusive", next.to_string()),
            ("from_utc", moment(from)),
            ("to_utc", moment(to)),
            ("view_tzid", ask.zone.clone()),
        ];
        let mut events = self.read::<Vec<CalendarEvent>>(&ask.workspace, "events", &query).await?;
        for event in &mut events {
            event.view_tzid.clone_from(&ask.zone);
        }
        let Some(event) = pick_event_for_date(&events, ask.date) else { return Ok(None) };
        let query = [("event_id", event.id.clone())];
        let spans = self.read::<Vec<ActivitySpan>>(&ask.workspace, "activity-spans", &query).await;
        Ok(Some(Found { event, spans }))
    }

    /// Once more after a failure that may pass.
    async fn read<T: DeserializeOwned>(&self, workspace: &str, what: &str, query: &[(&str, String)]) -> Result<T, Failure> {
        let mut attempt = 1;
        loop {
            match self.read_once(workspace, what, query).await {
                Err(Failure::RetryExhausted) if attempt < ATTEMPTS => {
                    tokio::time::sleep(Duration::from_millis(25) * attempt).await;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    async fn read_once<T: DeserializeOwned>(
        &self,
        workspace: &str,
        what: &str,
        query: &[(&str, String)],
    ) -> Result<T, Failure> {
        let address = format!("{}/workspaces/{workspace}/calendar/{what}", self.address);
        let request = shared_client().get(address).timeout(REQUEST_TIMEOUT).query(query);
        let response = AuthenticatedRequest::new(shared_client(), self.account.clone(), request)
            .send()
            .await
            .map_err(|_| Failure::RetryExhausted)?;
        match response.status() {
            status if status.is_success() => response.json().await.map_err(|_| Failure::InvalidResponse),
            StatusCode::NOT_FOUND | StatusCode::NOT_IMPLEMENTED => Err(Failure::EndpointUnavailable),
            status if status.is_server_error() || matches!(status.as_u16(), 408 | 425 | 429) => Err(Failure::RetryExhausted),
            _ => Err(Failure::RequestFailed),
        }
    }
}
