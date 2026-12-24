//! WP-1 live orchestration debug console — Server-Sent Events route.
//!
//! `GET /wp1/diagnostics/console/stream` streams the NON-AUTHORITATIVE WP-1
//! orchestration console ([`crate::console_stream`]) as `text/event-stream`. It
//! makes the swarm-lane/message diagnostics (MT-008), operator-chat launch
//! activity (MT-012), and cloud-access/CLI-bridge login (MT-015) observable and
//! provable HEADLESSLY via a live text stream — instead of the fragile
//! "screenshot a pop-out window" path.
//!
//! On connect the endpoint replays the bounded recent history, then follows the
//! live tail. A scoped reader that lags the shared broadcast ring silently
//! resumes from later authorized entries: reporting the shared skipped count
//! would leak the volume of foreign-scope events. A periodic keep-alive comment
//! holds the connection open through idle periods.
//!
//! Only the signed-in session that the workspace is mounted for may open the
//! stream, and the stream ends with that session, its workspace grant or the
//! mount (see [`CallerWatch`]).
//!
//! This is a DISPLAY/STREAM surface only. The durable authority for every event
//! is PostgreSQL/EventLedger + the Flight Recorder; dropping, lagging, or closing
//! this stream never affects durable state.

use std::convert::Infallible;
use std::time::Duration;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::sse::{Event, KeepAlive, Sse},
    routing::get,
    Extension, Json, Router,
};
use futures::stream::{Stream, StreamExt};
use tokio::sync::broadcast::{error::RecvError, Receiver};
use tokio::time::Instant;

use crate::api::account_scope::RequestAccountScope;
use crate::api::authority::{self, AuthorizedResourceContext};
use crate::api::MountedStreamsEnd;
use crate::console_stream::{ConsoleBroadcast, ConsoleEntry, CONSOLE_ENTRY_SCHEMA_ID};
use crate::storage::surreal::resource_authority::ResourceAction;
use crate::swarm_orchestration::resource_scope::{
    ExactResourceScopeAttribution, ResourceAccessGrantAssociation,
};
use crate::AccountBootstrapState;

/// How many recent-history entries to replay to a subscriber on connect.
const REPLAY_LIMIT: usize = crate::console_stream::DEFAULT_HISTORY_CAPACITY;

/// Keep-alive comment interval so idle connections (no live events) stay open
/// through proxies and the native client's read loop.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// How often an open stream looks whether its session, account, workspace or grant was revoked.
const REVOCATION_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// How old the last session read may get while nothing is delivered. Only that read shows expiry.
const IDLE_SESSION_READ_AGE: Duration = Duration::from_secs(5);

/// A session read that takes longer counts as failed.
const SESSION_READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct ConsoleStreamState {
    hub: ConsoleBroadcast,
    authority: AccountBootstrapState,
}

pub fn routes(hub: ConsoleBroadcast, authority: AccountBootstrapState) -> Router {
    Router::new()
        .route(
            "/wp1/diagnostics/console/stream",
            authority::mounted_caller_only(
                Some(authority.clone()), "fs.read", ResourceAction::Read, get(console_stream),
            ),
        )
        .with_state(ConsoleStreamState { hub, authority })
}

/// Follows the caller of one open stream. The in-process lifecycle registry shows logout and every
/// revocation at once; expiry and the channel binding only show in a session read. A check that
/// fails for any reason ends the stream.
struct CallerWatch {
    authority: AccountBootstrapState,
    headers: HeaderMap,
    grant: ResourceAccessGrantAssociation,
    next_check: Instant,
    session_read_at: Instant,
}

impl CallerWatch {
    fn open(
        authority: AccountBootstrapState,
        headers: HeaderMap,
        exact: &ExactResourceScopeAttribution,
        caller: AuthorizedResourceContext,
    ) -> Option<Self> {
        let grant = ResourceAccessGrantAssociation {
            exact: exact.clone(),
            resource_id: caller.resource_id,
            grant_id: caller.record_user_scope.grant_id?,
            // The decision does not carry the version, and revocation goes by the grant id.
            grant_version: 0,
            policy_version: caller.policy_version,
            capability_id: caller.capability_id,
            action: ResourceAction::Read.as_str().to_owned(),
            purpose: "console_stream".to_owned(),
        };
        let lifecycle = authority.surreal.resource_access_lifecycle();
        // `register_authorization` would activate an unknown scope; only a mount may do that.
        lifecycle.authorize(exact).ok()?;
        lifecycle.register_authorization(grant.clone()).ok()?;
        let now = Instant::now();
        Some(Self {
            authority,
            headers,
            grant,
            next_check: now + REVOCATION_CHECK_INTERVAL,
            session_read_at: now,
        })
    }

    fn is_revoked(&self) -> bool {
        self.authority.surreal.resource_access_lifecycle().authorize_association(&self.grant).is_err()
    }

    /// Whether the caller may still be served, judged by a session read no older than `max_age`.
    async fn admits(&mut self, max_age: Duration) -> bool {
        self.next_check = Instant::now() + REVOCATION_CHECK_INTERVAL;
        if self.is_revoked() {
            return false;
        }
        if self.session_read_at.elapsed() < max_age {
            return true;
        }
        let read_at = Instant::now();
        let read = Box::pin(authority::mounted_session_is_current(
            &self.authority, &self.headers, &self.grant.exact,
        ));
        let current = matches!(tokio::time::timeout(SESSION_READ_TIMEOUT, read).await, Ok(true));
        self.session_read_at = read_at;
        current && !self.is_revoked()
    }
}

/// The entries published after the replay, until the hub closes or the caller is refused.
struct LiveTail {
    rx: Receiver<ConsoleEntry>,
    watch: CallerWatch,
    next_visible_seq: u64,
    /// How many of the next entries were already published when the session was last read. They
    /// need no read of their own, so a burst costs one read instead of one for each entry.
    covered: u64,
}

impl LiveTail {
    async fn next(&mut self) -> Option<Event> {
        loop {
            // Not only when the wait below times out: entries of other accounts can keep the
            // channel busy without ever reaching this reader.
            if Instant::now() >= self.watch.next_check
                && !self.watch.admits(IDLE_SESSION_READ_AGE).await
            {
                return None;
            }
            let received = match tokio::time::timeout_at(self.watch.next_check, self.rx.recv()).await {
                Ok(received) => received,
                Err(_) => continue,
            };
            let entry = match received {
                Ok(entry) => entry,
                // The shared ring can lag because another account is noisy. Do
                // not reveal that account's skipped-event count to this reader.
                Err(RecvError::Lagged(skipped)) => {
                    self.covered = self.covered.saturating_sub(skipped);
                    continue;
                }
                // The hub was dropped (process shutdown): end the stream cleanly.
                Err(RecvError::Closed) => return None,
            };
            let covered = self.covered > 0;
            self.covered = self.covered.saturating_sub(1);
            if !entry_is_authorized(&entry, &self.watch.grant.exact) {
                continue;
            }
            if covered {
                if self.watch.is_revoked() {
                    return None;
                }
            } else {
                let published = self.rx.len() as u64;
                if !self.watch.admits(Duration::ZERO).await {
                    return None;
                }
                self.covered = published;
            }
            let event = entry_to_event(entry, self.next_visible_seq);
            self.next_visible_seq = self.next_visible_seq.wrapping_add(1);
            return Some(event);
        }
    }
}

async fn console_stream(
    State(state): State<ConsoleStreamState>,
    scope: RequestAccountScope,
    Extension(caller): Extension<AuthorizedResourceContext>,
    mount: Option<Extension<MountedStreamsEnd>>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, (StatusCode, Json<serde_json::Value>)> {
    let exact_scope = scope.into_exact();
    let watch = CallerWatch::open(state.authority, headers, &exact_scope, caller)
        .ok_or_else(authority::constant_denial)?;
    // Receiver creation and history capture share the publication mutex, making
    // replay a strict prefix and live delivery a strict suffix.
    let (rx, replay) = state.hub.subscribe_with_recent(REPLAY_LIMIT);

    let authorized_replay = replay
        .into_iter()
        .filter(|entry| entry_is_authorized(entry, &exact_scope))
        .collect::<Vec<_>>();
    let next_visible_seq = authorized_replay.len() as u64;
    let replay_stream = futures::stream::iter(authorized_replay.into_iter().enumerate().map(
        |(visible_seq, entry)| Ok::<Event, Infallible>(entry_to_event(entry, visible_seq as u64)),
    ));

    let live_stream = futures::stream::unfold(
        LiveTail { rx, watch, next_visible_seq, covered: 0 },
        |mut tail| async move {
            let event = tail.next().await?;
            Some((Ok::<Event, Infallible>(event), tail))
        },
    );

    // Raced from outside the tail, so a session read in progress cannot delay the unmount.
    let mount_ended = async move {
        match mount {
            Some(Extension(mount)) => mount.reached().await,
            None => std::future::pending().await,
        }
    };
    let stream = replay_stream.chain(live_stream).take_until(mount_ended);

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(KEEP_ALIVE_INTERVAL)
            .text("keep-alive"),
    ))
}

fn entry_is_authorized(entry: &ConsoleEntry, exact: &ExactResourceScopeAttribution) -> bool {
    entry.resource_scope.as_ref() == Some(exact)
}

/// Render one console entry as an SSE event: the schema id is the event name, the
/// monotonic `seq` is the SSE `id`, and the JSON entry is the data. Serialization
/// of this plain struct cannot fail; a comment fallback keeps the stream alive if
/// it somehow did.
fn entry_to_event(mut entry: ConsoleEntry, visible_seq: u64) -> Event {
    entry.seq = visible_seq;
    Event::default()
        .event(CONSOLE_ENTRY_SCHEMA_ID)
        .id(visible_seq.to_string())
        .json_data(&entry)
        .unwrap_or_else(|_| Event::default().comment("console entry serialization failed"))
}
