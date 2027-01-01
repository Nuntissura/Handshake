//! The sessions under which the Flight Recorder uses the store (MT-225).
//!
//! No recorder statement runs as root. The recorder has two record users that exist only for it:
//! the writer adds rows and reads them back, the purge user deletes them. A read for a signed-in
//! person runs as that person. The secret of the two record users is made in memory, only its
//! verifier is stored, and it is replaced with every sign-in.

use std::{
    sync::{Mutex as StdMutex, Weak},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use sha2::Digest;
use surrealdb::types::{Object, SurrealValue, Value};
use tokio::sync::Mutex;

use super::{
    current_record_user_scope, RecordSignin, SurrealClient, SurrealStorage, SurrealStorageError,
};

const WRITER_ACCESS: &str = "flight_recorder_writer";
const PURGE_ACCESS: &str = "flight_recorder_purge";
/// The only capability under which a person reads the recorder with the own login.
const READ_CAPABILITY: &str = "fr.read";
/// The sessions are replaced well before the store ends them.
const SESSION_REFRESH: Duration = Duration::from_secs(60 * 60);
/// The most time that a close waits for queued recorder rows.
pub(crate) const RECORDER_DRAIN_LIMIT: Duration = Duration::from_secs(5);

const CONFIGURE_ACCESS_SQL: &str = "\
    UPSERT type::record('flight_recorder_access_config', 'writer') CONTENT { \
        key_version: $key_version, verifier: $writer_verifier, not_after: time::now() + 1d }; \
    UPSERT type::record('flight_recorder_access_config', 'purge') CONTENT { \
        key_version: $key_version, verifier: $purge_verifier, not_after: time::now() + 1d };";

/// A recorder whose queued rows must be written before the store closes.
#[async_trait]
pub(crate) trait RecorderDrain: Send + Sync {
    /// Writes what is queued. What it cannot write within `limit` it counts and logs.
    async fn drain_before_close(&self, limit: Duration);
}

/// Who a recorder statement runs as.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RecorderSession {
    Writer,
    Purge,
    /// The person of the request, if it is authorized to read the recorder; otherwise the writer,
    /// and the statement itself has to name whose rows it may return.
    Request,
}

/// What one store keeps for its recorders.
#[derive(Default)]
pub(super) struct RecorderStore {
    sessions: Mutex<Option<RecorderSessions>>,
    drains: StdMutex<Vec<Weak<dyn RecorderDrain>>>,
}

struct RecorderSessions {
    writer: SurrealClient,
    purge: SurrealClient,
    signed_in: Instant,
}

#[derive(SurrealValue)]
struct VerifierConfiguration {
    key_version: String,
    writer_verifier: String,
    purge_verifier: String,
}

#[derive(SurrealValue)]
struct RecorderSigninParams {
    key_version: String,
    secret_hex: String,
}

fn verifier(role: &str, key_version: &str, secret_hex: &str) -> String {
    let mut digest = sha2::Sha256::new();
    digest.update(b"handshake-flight-recorder-access-v1|");
    digest.update(role.as_bytes());
    digest.update(b"|");
    digest.update(key_version.as_bytes());
    digest.update(b"|");
    digest.update(secret_hex.as_bytes());
    hex::encode(digest.finalize())
}

fn access_unavailable(reason: &'static str) -> SurrealStorageError {
    SurrealStorageError::InvalidModelLaneRecord { reason }
}

impl RecorderStore {
    /// Lets go of the sessions. A kept session would keep the engine of a closed store alive.
    pub(super) async fn end_sessions(&self) {
        self.sessions.lock().await.take();
    }

    /// The session of the writer or of the purge user. `client` is the leased root handle, which is
    /// used only to store the verifiers of a new secret.
    async fn session(
        &self,
        client: &SurrealClient,
        namespace: &str,
        database: &str,
        purge: bool,
    ) -> Result<SurrealClient, SurrealStorageError> {
        let mut sessions = self.sessions.lock().await;
        if let Some(current) = sessions
            .as_ref()
            .filter(|current| current.signed_in.elapsed() < SESSION_REFRESH)
        {
            return Ok(if purge { &current.purge } else { &current.writer }.clone());
        }
        let mut secret = zeroize::Zeroizing::new([0_u8; 32]);
        getrandom::getrandom(&mut secret[..])
            .map_err(|_| access_unavailable("no secret for the Flight Recorder store users"))?;
        let secret_hex = zeroize::Zeroizing::new(hex::encode(&secret[..]));
        let key_version = uuid::Uuid::now_v7().to_string();
        client
            .query(CONFIGURE_ACCESS_SQL)
            .bind(SurrealValue::into_value(VerifierConfiguration {
                writer_verifier: verifier("writer", &key_version, &secret_hex),
                purge_verifier: verifier("purge", &key_version, &secret_hex),
                key_version: key_version.clone(),
            }))
            .await?
            .check()?;
        let mut signed_in = Vec::with_capacity(2);
        for access in [WRITER_ACCESS, PURGE_ACCESS] {
            let session = client.clone();
            session.use_ns(namespace).use_db(database).await?;
            session
                .signin(RecordSignin {
                    namespace: namespace.to_owned(),
                    database: database.to_owned(),
                    access: access.to_owned(),
                    params: RecorderSigninParams {
                        key_version: key_version.clone(),
                        secret_hex: secret_hex.to_string(),
                    },
                })
                .await?;
            signed_in.push(session);
        }
        let (Some(purge_session), Some(writer)) = (signed_in.pop(), signed_in.pop()) else {
            return Err(access_unavailable("Flight Recorder store users are not signed in"));
        };
        let chosen = if purge { &purge_session } else { &writer }.clone();
        *sessions = Some(RecorderSessions {
            writer,
            purge: purge_session,
            signed_in: Instant::now(),
        });
        Ok(chosen)
    }
}

impl SurrealStorage {
    /// Runs recorder statements as the given user and returns the checked response.
    pub(crate) async fn flight_recorder_query(
        &self,
        session: RecorderSession,
        statement: String,
        bindings: Object,
    ) -> Result<surrealdb::IndexedResults, SurrealStorageError> {
        let bindings = Value::Object(bindings);
        let as_person = matches!(session, RecorderSession::Request)
            && current_record_user_scope()
                .is_some_and(|scope| scope.capability_id == READ_CAPABILITY);
        if as_person {
            return self
                .with_data_operation(move |database| {
                    Box::pin(async move {
                        Ok(database.client.query(statement).bind(bindings).await?.check()?)
                    })
                })
                .await;
        }
        let purge = matches!(session, RecorderSession::Purge);
        let inner = std::sync::Arc::clone(&self.inner);
        let leased = self.with_lease(move |client| {
            Box::pin(async move {
                let session = inner
                    .flight_recorder
                    .session(
                        client,
                        inner.config.namespace(),
                        inner.config.database(),
                        purge,
                    )
                    .await?;
                Ok(session.query(statement).bind(bindings).await?.check()?)
            })
        });
        let timeout = self.effective_statement_timeout();
        match tokio::time::timeout(timeout, leased).await {
            Ok(result) => result,
            Err(_) => Err(SurrealStorageError::StatementTimeout {
                waited_ms: timeout.as_millis(),
            }),
        }
    }

    /// Makes [`Self::shutdown`] write the queued rows of `recorder` first.
    pub(crate) fn drain_recorder_on_shutdown(&self, recorder: Weak<dyn RecorderDrain>) {
        let mut drains = self
            .inner
            .flight_recorder
            .drains
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        drains.retain(|drain| drain.strong_count() > 0);
        drains.push(recorder);
    }

    /// Writes the queued rows of every recorder of this store, within one time limit for all.
    pub(super) async fn drain_recorders(&self) {
        let drains: Vec<_> = self
            .inner
            .flight_recorder
            .drains
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        let started = Instant::now();
        for recorder in drains {
            recorder
                .drain_before_close(RECORDER_DRAIN_LIMIT.saturating_sub(started.elapsed()))
                .await;
        }
    }
}
