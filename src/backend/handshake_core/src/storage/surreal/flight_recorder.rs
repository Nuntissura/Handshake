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

/// MT-225 AC225-6 at the store: what a signed-in person can read through the table permissions. No
/// account signs in through the application, so no Windows password-storage entry is made.
#[cfg(test)]
mod tests {
    use std::time::Duration;

    use uuid::Uuid;

    use super::super::resource_authority::{
        ProvisionedPrincipal, RecordUserScope, ResourceAction, ResourceGrantSpec, ResourceKind,
    };
    use super::*;
    use crate::flight_recorder::surreal::{system_event, SurrealFlightRecorder};
    use crate::flight_recorder::FlightRecorder;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const BINDING: &str = "flight-recorder-denial-binding";

    async fn person(
        storage: &SurrealStorage,
        name: &str,
        ttl: Duration,
    ) -> Result<ProvisionedPrincipal, Box<dyn std::error::Error>> {
        Ok(storage
            .provision_principal(
                &format!("{name}-account"),
                &format!("{name}-principal"),
                "human_account",
                &format!("{name}-actor"),
                "Operator",
                &[READ_CAPABILITY.to_owned(), "memory.read".to_owned()],
                &format!("{name}-space"),
                Some(BINDING),
                ttl,
            )
            .await?)
    }

    /// Registers the recorder of `workspace` for `owner` and grants `capability` on it.
    async fn granted(
        storage: &SurrealStorage,
        owner: &ProvisionedPrincipal,
        workspace: &str,
        capability: &str,
    ) -> Result<(String, String), Box<dyn std::error::Error>> {
        let resource = storage
            .register_protected_resource(
                &owner.identity,
                ResourceKind::FlightRecorder,
                workspace,
                None,
                "account_private",
            )
            .await?;
        let grant = storage
            .grant_resource(
                &owner.identity.account_id,
                &owner.identity.access_space_id,
                ResourceGrantSpec {
                    principal_id: owner.identity.principal_id.clone(),
                    resource_id: resource.resource_id.clone(),
                    actions: vec![ResourceAction::Read],
                    capability_ids: vec![capability.to_owned()],
                    expires_at: Some(owner.session.expires_at),
                    delegation_chain: Vec::new(),
                },
            )
            .await?;
        Ok((resource.resource_id, grant.grant_id))
    }

    /// The events that the store gives `reader`. A refused sign-in gives none.
    async fn visible(
        storage: &SurrealStorage,
        reader: &ProvisionedPrincipal,
        resource_id: &str,
    ) -> Vec<Uuid> {
        let scope = RecordUserScope {
            grant_id: None,
            workspace_id: None,
            session_token: reader.session.token.clone(),
            channel_binding_hash: Some(BINDING.to_owned()),
            resource_id: resource_id.to_owned(),
            session_id: reader.session.session_id.clone(),
            capability_id: READ_CAPABILITY.to_owned(),
            action: ResourceAction::Read,
        };
        let read = storage
            .with_record_user_scope(
                scope,
                storage.flight_recorder_query(
                    RecorderSession::Request,
                    "SELECT VALUE event_id FROM flight_recorder_events;".to_owned(),
                    Object::new(),
                ),
            )
            .await;
        match read {
            Ok(mut response) => response.take::<Vec<Uuid>>(0).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    #[tokio::test]
    async fn recorder_rows_are_visible_only_with_a_live_grant_for_fr_read() -> TestResult {
        let backend = crate::storage::tests::embedded_test_backend().await?;
        let storage = backend.storage.clone();
        let recorder = SurrealFlightRecorder::new(storage.clone(), 7)?;
        let long = Duration::from_secs(600);
        let short = Duration::from_secs(8);

        let owner = person(&storage, "owner", long).await?;
        let other = person(&storage, "other", long).await?;
        let viewer = person(&storage, "viewer", long).await?;
        let brief = person(&storage, "brief", short).await?;
        let (owner_resource, owner_grant) =
            granted(&storage, &owner, "fr-owner", READ_CAPABILITY).await?;
        let (other_resource, _) = granted(&storage, &other, "fr-other", READ_CAPABILITY).await?;
        let (viewer_resource, _) = granted(&storage, &viewer, "fr-viewer", "memory.read").await?;
        let (brief_resource, _) = granted(&storage, &brief, "fr-brief", READ_CAPABILITY).await?;

        let mut ids = Vec::new();
        for workspace in ["fr-owner", "fr-viewer", "fr-brief"] {
            let event = system_event("denial fixture", "test").with_wsids(vec![workspace.to_owned()]);
            ids.push(event.event_id);
            recorder.record_event(event).await?;
        }
        recorder.flush().await?;

        assert_eq!(visible(&storage, &owner, &owner_resource).await, [ids[0]]);
        // Another account: with its own grant it sees nothing of the owner, also when it names the
        // owner's resource.
        assert!(visible(&storage, &other, &other_resource).await.is_empty());
        assert!(visible(&storage, &other, &owner_resource).await.is_empty());
        // A grant without fr.read.
        assert!(visible(&storage, &viewer, &viewer_resource).await.is_empty());

        storage.revoke_grant(&owner_grant).await?;
        assert!(visible(&storage, &owner, &owner_resource).await.is_empty());

        assert_eq!(visible(&storage, &brief, &brief_resource).await, [ids[2]]);
        tokio::time::sleep(short).await;
        assert!(visible(&storage, &brief, &brief_resource).await.is_empty());
        storage.revoke_session(&other.session.session_id).await?;
        assert!(visible(&storage, &other, &other_resource).await.is_empty());

        drop(recorder);
        drop(storage);
        backend.close_and_remove().await?;
        Ok(())
    }
}
