//! Native sign-in is process-bound. Only the durable, bounded lease is a database session.
use super::{account_event, LocalSessionContext, ResourceAuthorityError, SurrealStorage};
use crate::storage::surreal::{
    self as db, event_ledger, preferences::account_session::{AccountSessionPreference, GUARD_SQL, WRITE_SQL},
    resource_authority::{administrator_binding_expiry, AdministratorPasswordLoginBinding},
};
use crate::{
    api::stage::{verified_native_binding, NativeProcessIdentity},
    kernel::KernelEventType,
    preferences::AccountSessionDuration,
};
use chrono::{DateTime, TimeDelta, Utc};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::{Arc, Mutex}};
use surrealdb::types::{Datetime, Object, RecordId, SurrealValue};
use tokio::sync::Notify;

type Result<T> = std::result::Result<T, ResourceAuthorityError>;

#[derive(serde::Serialize)]
pub(crate) struct LocalSessionLifetime {
    pub lifetime: AccountSessionDuration,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub ended: bool,
}

#[derive(Default)]
pub(crate) struct NativeLogins {
    // Retired digests stay distinguishable from credentials never enrolled by this Core.
    by_digest: Mutex<HashMap<String, Option<Arc<Parent>>>>,
    admitted: Notify,
}

#[derive(Clone)]
struct Parent {
    context: LocalSessionContext,
    process: NativeProcessIdentity,
    channel: String,
    generation: Object,
    deadline: DateTime<Utc>,
    lease: DateTime<Utc>,
    revision: i64,
}

fn denied() -> ResourceAuthorityError {
    ResourceAuthorityError::InvalidInput("authentication denied")
}

fn unavailable() -> ResourceAuthorityError {
    db::SurrealStorageError::ResourceAuthorityUnavailable.into()
}

impl NativeLogins {
    pub(crate) fn forget_session(&self, id: &str) -> Result<()> {
        self.retire(|entry| entry.context.session_id == id)
    }

    pub(crate) fn forget_account(&self, id: &str) -> Result<()> {
        self.retire(|entry| entry.context.identity.account_id == id)
    }

    fn retire(&self, matches: impl Fn(&Parent) -> bool) -> Result<()> {
        for entry in self.by_digest.lock().map_err(|_| unavailable())?.values_mut() {
            if entry.as_deref().is_some_and(&matches) {
                *entry = None;
            }
        }
        Ok(())
    }

    fn lookup(&self, digest: &str) -> Result<Option<Arc<Parent>>> {
        match self.by_digest.lock().map_err(|_| unavailable())?.get(digest) {
            None => Ok(None),
            Some(None) => Err(denied()),
            Some(Some(parent)) => Ok(Some(parent.clone())),
        }
    }

    // Called after queue/lease waits, including retained clients and nested transactions.
    // Publication here must never acquire a second writer or renew an elapsed lease.
    pub(crate) fn check(&self, digest: &str, channel: Option<&str>) -> std::result::Result<(), db::SurrealStorageError> {
        use db::SurrealStorageError::{ResourceAuthorityUnavailable, TransactionAuthorityRequired};
        let parent = {
            let map = self.by_digest.lock().map_err(|_| ResourceAuthorityUnavailable)?;
            match map.get(digest) {
                None => return Ok(()),
                Some(None) => return Err(TransactionAuthorityRequired),
                Some(Some(parent)) => parent.clone(),
            }
        };
        if channel != Some(parent.channel.as_str())
            || verified_native_binding(&parent.channel).as_ref() != Some(&parent.process)
            || Utc::now() >= parent.lease.min(parent.deadline)
            || !self.by_digest.lock().map_err(|_| ResourceAuthorityUnavailable)?
                .get(digest).and_then(Option::as_ref).is_some_and(|p| Arc::ptr_eq(p, &parent))
        {
            return Err(TransactionAuthorityRequired);
        }
        Ok(())
    }
}

#[derive(SurrealValue)]
struct LoginRow {
    issued_at: Datetime,
    expires_at: Datetime,
    administrator_login_binding: Option<AdministratorPasswordLoginBinding>,
}

// Read the original identity, channel, token digest, epochs, delegation and policy as one
// generation. Only unrelated authorization touches can race this compare and swap.
const GENERATION: &str = "SELECT * OMIT authorization_touch_nonce FROM ONLY $login";
const COMMIT: &str = r#"
BEGIN TRANSACTION;
LET $snapshot = ({GENERATION});
IF $snapshot = NONE OR $snapshot != $generation OR $login.expires_at != $old_lease
    OR $snapshot.revoked_at != NONE OR $snapshot.authentication_strength != 'credential_exchange'
    OR $snapshot.token_hash != $digest OR $snapshot.channel_binding_hash != $channel
    OR $snapshot.account_id != $account OR $snapshot.principal_id != $principal
    OR $snapshot.access_space_id != $space OR $principal.principal_kind != 'human_account'
    OR $snapshot.delegation_chain != [record::id($principal)] OR $snapshot.parent_session_id != NONE
    OR $snapshot.policy_version != $policy OR $snapshot.issued_at > time::now()
    OR (!$renew AND !fn::mt109_session_live($login))
    OR ($ended != ($new_lease <= time::now())) {
    THROW 'HSK-403-PROTECTED-RESOURCE';
};
IF $snapshot.administrator_login_binding != NONE
    AND !fn::wp012_administrator_login_binding_current($snapshot.administrator_login_binding) {
    THROW 'HSK-403-PROTECTED-RESOURCE';
};
{GUARD}
UPDATE $login SET expires_at = $new_lease;
IF $ended {
    UPDATE $login SET revoked_at = time::now();
} ELSE IF !fn::mt109_session_live($login) {
    THROW 'HSK-403-PROTECTED-RESOURCE';
};
{WRITE}
INSERT INTO kernel_event_ledger $event;
COMMIT TRANSACTION;
"#;

enum Operation {
    Admission,
    Change(AccountSessionDuration, Arc<Parent>),
    Renew(Arc<Parent>),
}

fn effective_deadline(
    lifetime: AccountSessionDuration,
    issued_at: DateTime<Utc>,
    administrator: Option<&AdministratorPasswordLoginBinding>,
) -> Result<DateTime<Utc>> {
    let limit = DateTime::from_timestamp_nanos(i64::MAX);
    // The grant must still be live even when the new preference ends the login now.
    let ceiling = match administrator {
        Some(binding) => administrator_binding_expiry(binding, limit)?,
        None => limit,
    };
    let requested = lifetime.deadline(issued_at)
        .map_err(|_| ResourceAuthorityError::InvalidInput("invalid session lifetime"))?;
    Ok(requested.unwrap_or(limit).min(ceiling))
}

impl SurrealStorage {
    pub(crate) async fn apply_local_session_lifetime(
        &self, token: &str, channel: &str, choice: Option<AccountSessionDuration>,
    ) -> Result<LocalSessionLifetime> {
        let context = self.authenticate_local_session(token, channel).await?;
        let digest = hex::encode(Sha256::digest(token.as_bytes()));
        let channel = channel.to_owned();
        self.with_owned_authority_mutation(move |storage| async move {
            let previous = storage.inner.native_logins.lookup(&digest)?;
            let operation = match (choice, previous) {
                (None, None) => Operation::Admission,
                (Some(choice), Some(previous)) => Operation::Change(choice, previous),
                _ => return Err(denied()),
            };
            storage.commit_lifetime(digest, context, channel, operation).await
        }).await?
    }

    async fn commit_lifetime(
        &self, digest: String, context: LocalSessionContext, channel: String, operation: Operation,
    ) -> Result<LocalSessionLifetime> {
        let process = verified_native_binding(&channel).ok_or_else(denied)?;
        let identity = &context.identity;
        let account = RecordId::new("local_accounts", identity.account_id.clone());
        let principal = RecordId::new("principals", identity.principal_id.clone());
        let space = RecordId::new("access_spaces", identity.access_space_id.clone());
        let login = RecordId::new("authenticated_sessions", context.session_id.clone());
        let lookup = login.clone();
        let owner = identity.account_id.clone();
        let (generation, pref) = self.with_lease(move |client| Box::pin(async move {
            let broker = client.clone();
            let mut rows = broker.query(GENERATION).bind(("login", lookup)).await?.check()?;
            let generation: Option<Object> = rows.take(0)?;
            let pref = AccountSessionPreference::load(&broker, &owner).await;
            #[cfg(test)]
            if pref.is_err() { eprintln!("SESSION_LIFETIME phase=preference_read"); }
            Ok((generation, pref?))
        })).await?;
        let mut generation = generation.ok_or_else(denied)?;
        let row = LoginRow::from_value(surrealdb::types::Value::Object(generation.clone())).map_err(|_| denied())?;
        let issued_at = row.issued_at.into_inner();
        let old_lease = row.expires_at.into_inner();
        let now = Utc::now();
        let previous = match &operation {
            Operation::Admission => None,
            Operation::Change(_, parent) | Operation::Renew(parent) => Some(parent),
        };
        if let Some(parent) = previous {
            if parent.generation != generation || parent.channel != channel || parent.process != process
                || parent.lease != old_lease || parent.deadline <= now
                || parent.context.session_id != context.session_id {
                return Err(denied());
            }
        }
        let renew = matches!(operation, Operation::Renew(_));
        let lifetime = match &operation {
            Operation::Change(choice, _) => *choice,
            Operation::Renew(parent) if parent.revision != pref.revision => return Err(denied()),
            _ => pref.duration,
        };
        let expires_at = effective_deadline(lifetime, issued_at, row.administrator_login_binding.as_ref())?;
        if renew && previous.is_none_or(|parent| parent.deadline != expires_at) {
            return Err(denied());
        }
        let (binding, revision, write) = if matches!(operation, Operation::Change(..)) {
            let change = pref.change(&context, lifetime);
            #[cfg(test)]
            if change.is_err() { eprintln!("SESSION_LIFETIME phase=preference_bind"); }
            (change?, pref.revision.checked_add(1).ok_or_else(denied)?, WRITE_SQL)
        } else {
            (pref.guard(), pref.revision, "")
        };
        let ended = expires_at <= now;
        let lease = expires_at.min(now + TimeDelta::hours(12));
        let kind = if ended { KernelEventType::LocalAccountLogout } else { KernelEventType::SessionRenewed };
        let event = account_event(kind, identity, Some(&context.session_id), context.policy_version, context.delegation_chain.clone())?;
        let (_, write_event) = event_ledger::prepare_event(event).map_err(|_| unavailable())?;
        let event = event_ledger::LedgerBulkInsert::from(write_event);
        let sql = COMMIT.replace("{GENERATION}", GENERATION).replace("{GUARD}", GUARD_SQL).replace("{WRITE}", write);
        let expected = generation.clone();
        let issued_digest = digest.clone();
        let bound_channel = channel.clone();
        let policy = context.policy_version;
        if verified_native_binding(&channel).as_ref() != Some(&process) {
            return Err(denied());
        }
        self.with_lease(move |client| Box::pin(async move {
            let broker = client.clone();
            db::authority_mutation_submitted();
            let response = broker.query(sql)
                .bind(("login", login)).bind(("account", account)).bind(("principal", principal))
                .bind(("space", space)).bind(("policy", policy)).bind(("generation", expected))
                .bind(("digest", issued_digest)).bind(("channel", bound_channel))
                .bind(("old_lease", Datetime::from(old_lease))).bind(("new_lease", Datetime::from(lease)))
                .bind(("renew", renew)).bind(("ended", ended)).bind(("session_pref", binding))
                .bind(("event", event)).await;
            #[cfg(test)]
            if let Err(error) = &response {
                eprintln!("SESSION_LIFETIME phase=submit kind={}", error.kind_str());
            }
            let response = response?;
            #[cfg(test)]
            return db::LOCAL_LOGIN_STATEMENT.scope((), async { db::check_authority_mutation(response) }).await;
            #[cfg(not(test))]
            db::check_authority_mutation(response)
        })).await?;
        let parents = &self.inner.native_logins;
        if ended {
            self.resource_access_lifecycle().invalidate_session(&context.session_id).map_err(|_| unavailable())?;
            parents.by_digest.lock().map_err(|_| unavailable())?.insert(digest, None);
        } else {
            if self.resource_access_lifecycle().set_local_session_deadline(
                &context.session_id, &identity.account_id, &channel, &process, lease,
            ).is_err() {
                self.revoke_session_unfenced(&context.session_id).await?;
                return Err(denied());
            }
            generation.insert("expires_at", Datetime::from(lease));
            let parent = Parent { context, process, channel, generation, deadline: expires_at, lease, revision };
            parents.by_digest.lock().map_err(|_| unavailable())?.insert(digest, Some(Arc::new(parent)));
            parents.admitted.notify_one();
        }
        db::authority_mutation_settled();
        Ok(LocalSessionLifetime { lifetime, issued_at, expires_at, ended })
    }

    pub(crate) async fn wait_for_native_login(&self) {
        let logins = &self.inner.native_logins;
        while logins.by_digest.lock().is_ok_and(|map| map.values().all(Option::is_none)) {
            logins.admitted.notified().await;
        }
    }

    pub(crate) async fn prepare_native_session(&self, token: &str, channel: &str) -> Result<()> {
        let digest = hex::encode(Sha256::digest(token.as_bytes()));
        let Some(parent) = self.inner.native_logins.lookup(&digest)? else {
            return Ok(());
        };
        if parent.channel != channel || verified_native_binding(channel).as_ref() != Some(&parent.process)
            || parent.deadline <= Utc::now() {
            return Err(denied());
        }
        // An existing writer cannot admit another writer. Its canonical transaction must
        // reject an elapsed lease; the monitor or a fresh request can renew afterwards.
        if db::AUTHORITY_MUTATION_SUBMITTED.try_with(|_| ()).is_ok() {
            return Ok(());
        }
        self.renew_if_due(digest, parent).await
    }

    async fn renew_if_due(&self, digest: String, parent: Arc<Parent>) -> Result<()> {
        if parent.lease >= parent.deadline || parent.lease > Utc::now() + TimeDelta::hours(1) {
            return Ok(());
        }
        self.with_owned_authority_mutation(move |storage| async move {
            let current = storage.inner.native_logins.lookup(&digest)?.ok_or_else(denied)?;
            if !Arc::ptr_eq(&current, &parent) {
                // A concurrent PUT or renewal won the race. Never overwrite its decision.
                return Ok(());
            }
            storage.commit_lifetime(digest, parent.context.clone(), parent.channel.clone(), Operation::Renew(parent)).await?;
            Ok::<_, ResourceAuthorityError>(())
        }).await?
    }

    pub(crate) async fn refresh_native_logins(&self) -> Result<()> {
        let parents = &self.inner.native_logins;
        let snapshot: Vec<_> = parents.by_digest.lock().map_err(|_| unavailable())?.iter()
            .filter_map(|(digest, parent)| Some((digest.clone(), parent.clone()?))).collect();
        let mut result = Ok(());
        for (digest, parent) in snapshot {
            if verified_native_binding(&parent.channel).as_ref() != Some(&parent.process)
                || parent.deadline <= Utc::now()
            {
                let retired = self.with_owned_authority_mutation(move |storage| async move {
                    if storage.inner.native_logins.lookup(&digest)?.is_some_and(|p| Arc::ptr_eq(&p, &parent)) {
                        storage.revoke_session_unfenced(&parent.context.session_id).await?;
                    }
                    Ok::<_, ResourceAuthorityError>(())
                }).await?;
                if retired.is_err() { result = retired; }
            } else if let Err(error) = self.renew_if_due(digest, parent).await {
                result = Err(error);
            }
        }
        result
    }
}

#[test]
fn administrator_can_shorten_a_live_login_past_elapsed_time_but_cannot_restore_an_expired_grant() {
    fn administrator(grant_end: DateTime<Utc>) -> AdministratorPasswordLoginBinding {
        let mut policy = Object::new();
        policy.insert("mode", "no_expiry".to_owned());
        let mut origin = Object::new();
        origin.insert("administration_lifetime", policy.into_value());
        let mut grant = Object::new();
        grant.insert("expires_at", Datetime::from(grant_end));
        let mut row = Object::new();
        row.insert("origin", origin.into_value());
        row.insert("enroll", grant.into_value());
        for field in ["administration", "parent", "revoke", "assign"] {
            row.insert(field, Object::new().into_value());
        }
        for (field, table) in [("account", "local_accounts"), ("principal", "principals"), ("space", "access_spaces")] {
            row.insert(field, RecordId::new(table, uuid::Uuid::now_v7().to_string()));
        }
        for field in ["credential_revision", "account_epoch", "principal_epoch", "space_epoch",
            "account_policy", "principal_policy", "space_policy"] {
            row.insert(field, 1_i64.into_value());
        }
        row.insert("name", "administrator".to_owned());
        row.insert("profile", "MemberEnrollmentAdministrator".to_owned());
        row.insert("capabilities", Vec::<String>::new().into_value());
        AdministratorPasswordLoginBinding::from_value(row.into_value()).unwrap()
    }

    let now = Utc::now();
    let issued = now - TimeDelta::minutes(2);
    let shorter = AccountSessionDuration::Fixed { minutes: 1 };
    let grant_end = now + TimeDelta::hours(1);
    let live = administrator(grant_end);
    assert_eq!(effective_deadline(shorter, issued, Some(&live)).unwrap(), issued + TimeDelta::minutes(1));
    assert_eq!(effective_deadline(AccountSessionDuration::UntilClose {}, issued, Some(&live)).unwrap(), grant_end);
    let expired = administrator(now - TimeDelta::seconds(1));
    assert!(effective_deadline(shorter, issued, Some(&expired)).is_err());
}

#[cfg(all(test, not(feature = "os-keychain")))]
impl SurrealStorage {
    // Move the existing test login through a lease boundary, keeping its independent
    // process identity and the exact durable snapshot that production renewal requires.
    async fn backdate_native_login(&self, token: &str, elapsed: bool) -> (String, String) {
        let digest = hex::encode(Sha256::digest(token.as_bytes()));
        let current = self.inner.native_logins.lookup(&digest).unwrap().unwrap();
        let mut next = (*current).clone();
        let now = Utc::now();
        let issued = now - TimeDelta::minutes(2);
        next.generation.insert("issued_at", Datetime::from(issued));
        if elapsed {
            next.lease = now - TimeDelta::seconds(1);
            next.generation.insert("expires_at", Datetime::from(next.lease));
        }
        let login = RecordId::new("authenticated_sessions", current.context.session_id.clone());
        let lease = next.lease;
        self.with_lease(move |client| Box::pin(async move {
            let mut rows = client.clone().query(
                "UPDATE $login SET issued_at = $issued, expires_at = $lease RETURN VALUE id;"
            ).bind(("login", login.clone())).bind(("issued", Datetime::from(issued)))
             .bind(("lease", Datetime::from(lease))).await?.check()?;
            assert_eq!(rows.take::<Vec<RecordId>>(0)?, [login]);
            Ok(())
        })).await.unwrap();
        self.inner.native_logins.by_digest.lock().unwrap().insert(digest, Some(Arc::new(next)));
        (current.context.session_id.clone(), current.channel.clone())
    }

    pub(crate) async fn age_native_login_for_test(&self, token: &str) {
        self.backdate_native_login(token, false).await;
    }

    pub(crate) async fn elapse_native_lease_for_test(&self, token: &str) {
        let (id, channel) = self.backdate_native_login(token, true).await;
        let digest = hex::encode(Sha256::digest(token.as_bytes()));
        let parent = self.inner.native_logins.by_digest.lock().unwrap().insert(digest.clone(), None).unwrap();
        // Even a valid channel and bearer cannot restore a login without its volatile parent.
        assert!(self.authenticate_local_session(token, &channel).await.is_err());
        assert!(self.list_account_workspaces(token, &channel).await.is_err());
        let current = parent.as_ref().unwrap();
        let principal = RecordId::new("principals", current.context.identity.principal_id.clone());
        let expired = current.lease;
        self.inner.native_logins.by_digest.lock().unwrap().insert(digest, parent);
        // Make a policy check fail after the provisional lease write. The transaction
        // must roll it back, leaving the same parent eligible once the fault clears.
        let login = RecordId::new("authenticated_sessions", id);
        let lookup = principal.clone();
        self.with_lease(move |client| Box::pin(async move {
            client.clone().query("UPDATE $principal SET status = 'disabled';")
                .bind(("principal", lookup)).await?.check()?;
            Ok(())
        })).await.unwrap();
        assert!(self.prepare_native_session(token, &channel).await.is_err());
        self.with_lease(move |client| Box::pin(async move {
            let mut rows = client.clone().query(
                "UPDATE $principal SET status = 'enabled'; SELECT VALUE expires_at FROM $login;"
            ).bind(("principal", principal)).bind(("login", login)).await?.check()?;
            assert_eq!(rows.take::<Vec<Datetime>>(1)?, [Datetime::from(expired)]);
            assert!(expired <= Utc::now());
            Ok(())
        })).await.unwrap();
    }
}
