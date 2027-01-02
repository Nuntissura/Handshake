//! The ledger: who holds how much graphics memory, over every Handshake process of the installation.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use surrealdb::opt::auth::Record;
use surrealdb::types::{RecordId, SurrealValue};
use surrealdb::{Connection, Surreal};
use tokio::sync::Mutex;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::process::{standing, Standing};
use crate::{again_on_conflict, policy, signed, unsigned, Admitted, ClaimRequest, Holder, Outcome, Process, QuotaError};

const ACCESS: &str = "gpu_quota_accounting";
/// The accounting login is issued for 12 hours and replaced after 6.
const RENEW_AFTER: Duration = Duration::from_secs(6 * 60 * 60);

/// The central owner's port to the ledger of one policy. Every statement runs under the accounting login, never under
/// the system's.
///
/// Nothing gives memory back by itself: no time limit, sign-out, revoked client, policy change or new device. A claim
/// ends with [`Ledger::settle`] of its own operation, or with the proven end of its process.
pub struct Ledger<C: Connection> {
    /// Issues the accounting login, and does nothing else.
    issuer: Surreal<C>,
    namespace: String,
    database: String,
    policy: Uuid,
    login: Mutex<Option<(Surreal<C>, Instant)>>,
}

#[derive(SurrealValue)]
struct Login {
    service: String,
    secret: String,
}

#[derive(Clone, SurrealValue)]
struct ClaimRow {
    policy: RecordId,
    operation: String,
    module: String,
    client: i64,
    for_shell: bool,
    account: Option<String>,
    provenance: String,
    device: String,
    device_generation: i64,
    process_id: i64,
    process_birth: i64,
    shared: bool,
    charged_bytes: i64,
}

#[derive(SurrealValue)]
struct HolderRow {
    module: String,
    bytes: i64,
}

#[derive(SurrealValue)]
struct Answer {
    answer: String,
    revision: Option<i64>,
    max_in_flight: Option<i64>,
    missing: Option<i64>,
    holders: Option<Vec<HolderRow>>,
    others: Option<i64>,
    released: Option<i64>,
}

#[derive(SurrealValue)]
struct ProcessRow {
    process_id: i64,
    process_birth: i64,
}

impl<C: Connection> Ledger<C> {
    /// Open the ledger of `policy`. `issuer` is the host's own system login; it defines nothing here and only issues the
    /// accounting login, which can read this policy and keep its ledger, and cannot change the policy.
    ///
    /// # Errors
    ///
    /// [`QuotaError::HostQuotaUnavailable`] when there is no such active policy.
    pub async fn open(
        issuer: Surreal<C>,
        namespace: &str,
        database: &str,
        policy: Uuid,
    ) -> Result<Self, QuotaError> {
        let ledger = Self {
            issuer,
            namespace: namespace.to_owned(),
            database: database.to_owned(),
            policy,
            login: Mutex::new(None),
        };
        let session = ledger.issue(true).await?;
        *ledger.login.lock().await = Some((session, Instant::now()));
        Ok(ledger)
    }

    async fn login(&self) -> Result<Surreal<C>, QuotaError> {
        let mut login = self.login.lock().await;
        if let Some((session, since)) = login.as_ref() {
            if since.elapsed() < RENEW_AFTER {
                return Ok(session.clone());
            }
        }
        let session = self.issue(false).await?;
        *login = Some((session.clone(), Instant::now()));
        Ok(session)
    }

    /// Issue the accounting login with a new secret that stays in this process. Only a `first` one ends a revocation.
    async fn issue(&self, first: bool) -> Result<Surreal<C>, QuotaError> {
        let mut secret = Zeroizing::new([0_u8; 32]);
        getrandom::getrandom(&mut secret[..]).map_err(|error| QuotaError::Store(error.to_string()))?;
        let secret = Zeroizing::new(hex::encode(&secret[..]));
        let service = self.policy.to_string();
        let issued: Vec<RecordId> = self
            .issuer
            .query(
                "IF array::len(SELECT VALUE id FROM $policy WHERE state = 'active') = 1 \
                 AND ($first OR array::len(SELECT VALUE id FROM $service WHERE revoked_at = NONE) = 1) { \
                 UPSERT $service SET policy = $policy, verifier = $verifier, not_after = time::now() + 12h, \
                 revoked_at = NONE RETURN VALUE id } ELSE { [] };",
            )
            .bind(("first", first))
            .bind(("service", RecordId::new("gpu_quota_service", service.clone())))
            .bind(("policy", policy::id(self.policy)))
            .bind(("verifier", hex::encode(Sha256::digest(secret.as_bytes()))))
            .await?
            .check()?
            .take(0)?;
        if issued.is_empty() {
            return Err(QuotaError::HostQuotaUnavailable);
        }
        let session = self.issuer.clone();
        session.use_ns(&self.namespace).use_db(&self.database).await?;
        session
            .signin(Record {
                namespace: self.namespace.clone(),
                database: self.database.clone(),
                access: ACCESS.to_owned(),
                params: Login { service, secret: secret.to_string() },
            })
            .await?;
        Ok(session)
    }

    /// End the accounting login, for example when the installation's owner is disabled. Every later request is refused
    /// until a new ledger is opened; what is counted stays counted.
    ///
    /// # Errors
    ///
    /// [`QuotaError::Store`].
    pub async fn revoke(&self) -> Result<(), QuotaError> {
        self.issuer
            .query("UPDATE $service SET revoked_at = time::now();")
            .bind(("service", RecordId::new("gpu_quota_service", self.policy.to_string())))
            .await?
            .check()?;
        Ok(())
    }

    /// Ask for memory. Two requests at once never get the same memory: the database lets one of them go first and the
    /// other is decided again on what is left.
    ///
    /// An admission is no permission for the work itself (GPU-QUOTA-011): the caller has checked that before.
    ///
    /// # Errors
    ///
    /// The refusal. Every failure to decide is [`QuotaError::HostQuotaUnavailable`], never an admission.
    pub async fn admit(&self, request: ClaimRequest) -> Result<Admitted, QuotaError> {
        if request.device_free_bytes.is_some_and(|free| request.bytes > free) {
            return Err(QuotaError::DeviceFull);
        }
        self.open_claim("RETURN fn::gpu_quota_admit($id, $claim);", request).await
    }

    /// Enter memory the window took under the start allowance, as soon as this ledger can be reached (GPU-QUOTA-017).
    /// It is counted whatever the limit is by now. Only for the window, and together at most 1 GiB.
    ///
    /// # Errors
    ///
    /// As [`Ledger::admit`].
    pub async fn enter_start(&self, request: ClaimRequest) -> Result<Admitted, QuotaError> {
        self.open_claim("RETURN fn::gpu_quota_enter_start($id, $claim);", request).await
    }

    async fn open_claim(&self, statement: &'static str, request: ClaimRequest) -> Result<Admitted, QuotaError> {
        if standing(request.process) != Standing::Running {
            return Err(QuotaError::UnknownProcess);
        }
        if request.bytes == 0 {
            return Err(QuotaError::InvalidLimit);
        }
        let claim = Uuid::now_v7();
        let row = ClaimRow {
            policy: policy::id(self.policy),
            operation: request.operation.to_string(),
            module: request.module,
            client: signed(request.client)?,
            for_shell: request.for_shell,
            account: request.account,
            provenance: hex::encode(request.provenance),
            device: request.device,
            device_generation: signed(request.device_generation)?,
            process_id: i64::from(request.process.id),
            process_birth: signed(request.process.birth_100ns)?,
            shared: request.shared,
            charged_bytes: signed(request.bytes)?,
        };
        let asked = async {
            let login = self.login().await?;
            again_on_conflict(|| async {
                login
                    .query(statement)
                    .bind(("id", claim.to_string()))
                    .bind(("claim", row.clone()))
                    .await?
                    .check()?
                    .take::<Option<Answer>>(0)
            })
            .await
        };
        let answer = match asked.await {
            Ok(answer) => answer,
            Err(error) => {
                tracing::error!(target: "handshake_gpu_quota", %error, "graphics memory request not decided");
                None
            }
        };
        let Some(answer) = answer else {
            return Err(QuotaError::HostQuotaUnavailable);
        };
        match answer.answer.as_str() {
            "admitted" => Ok(Admitted {
                claim,
                operation: request.operation,
                policy_revision: unsigned(answer.revision.unwrap_or(0)),
                bytes: request.bytes,
                max_in_flight: u32::try_from(answer.max_in_flight.unwrap_or(1)).unwrap_or(1),
            }),
            "claims" => Err(QuotaError::TooManyClaims),
            "memory" => Err(QuotaError::NotEnough {
                missing_bytes: unsigned(answer.missing.unwrap_or(0)),
                holders: answer
                    .holders
                    .unwrap_or_default()
                    .into_iter()
                    .map(|holder| Holder { module: holder.module, bytes: unsigned(holder.bytes) })
                    .collect(),
                others_bytes: unsigned(answer.others.unwrap_or(0)),
            }),
            _ => Err(QuotaError::HostQuotaUnavailable),
        }
    }

    /// Say how much of an open claim is really in use on the device, staging included.
    ///
    /// # Errors
    ///
    /// As [`Ledger::settle`].
    pub async fn in_use(&self, claim: Uuid, operation: Uuid, bytes: u64) -> Result<(), QuotaError> {
        let bytes = signed(bytes)?;
        let login = self.login().await?;
        let answer = again_on_conflict(|| async {
            login
                .query("RETURN fn::gpu_quota_in_use($policy, $id, $operation, $bytes);")
                .bind(("policy", policy::id(self.policy)))
                .bind(("id", claim.to_string()))
                .bind(("operation", operation.to_string()))
                .bind(("bytes", bytes))
                .await?
                .check()?
                .take::<Option<Answer>>(0)
        })
        .await?;
        changed(answer).map(|_| ())
    }

    /// Settle a claim, asked for by its own operation. `still_held` is what the device still holds for it: `Some(0)`
    /// ends the claim, more keeps that much back, and `None` (not known) keeps all of it back. A claim that is kept back
    /// is settled by a later call with what is known by then; a claim that ended never again. Returns the bytes given back.
    ///
    /// # Errors
    ///
    /// [`QuotaError::NotYours`] for another operation, [`QuotaError::Settled`] the second time, [`QuotaError::MoreThanClaimed`].
    pub async fn settle(
        &self,
        claim: Uuid,
        operation: Uuid,
        outcome: Outcome,
        still_held: Option<u64>,
    ) -> Result<u64, QuotaError> {
        // An unknown outcome is no evidence of what the device holds, whatever the caller says with it.
        let keep = match outcome {
            Outcome::Unknown => None,
            _ => still_held.map(signed).transpose()?,
        };
        let login = self.login().await?;
        let answer = again_on_conflict(|| async {
            login
                .query("RETURN fn::gpu_quota_settle($policy, $id, $operation, $outcome, $keep);")
                .bind(("policy", policy::id(self.policy)))
                .bind(("id", claim.to_string()))
                .bind(("operation", operation.to_string()))
                .bind(("outcome", outcome.key().to_owned()))
                .bind(("keep", keep))
                .await?
                .check()?
                .take::<Option<Answer>>(0)
        })
        .await?;
        changed(answer)
    }

    /// Give back the memory of processes that have ended, and only of those: the system must say that exactly that
    /// process (number and start time) is gone. Memory shared with another process stays counted. Call it at start, when
    /// a Handshake process ends and before a refusal is final. Returns the bytes given back.
    ///
    /// # Errors
    ///
    /// [`QuotaError::Store`].
    pub async fn settle_ended_processes(&self) -> Result<u64, QuotaError> {
        let login = self.login().await?;
        let rows: Vec<ProcessRow> = login
            .query(
                "SELECT process_id, process_birth FROM gpu_quota_claim \
                 WHERE policy = $policy AND state IN ['open', 'kept_back'] AND shared = false;",
            )
            .bind(("policy", policy::id(self.policy)))
            .await?
            .check()?
            .take(0)?;
        let held: BTreeSet<(i64, i64)> = rows.into_iter().map(|row| (row.process_id, row.process_birth)).collect();
        let mut released = 0;
        for (id, birth) in held {
            let Ok(number) = u32::try_from(id) else { continue };
            if standing(Process { id: number, birth_100ns: unsigned(birth) }) != Standing::Ended {
                continue;
            }
            let answer = again_on_conflict(|| async {
                login
                    .query("RETURN fn::gpu_quota_process_ended($policy, $process, $birth);")
                    .bind(("policy", policy::id(self.policy)))
                    .bind(("process", id))
                    .bind(("birth", birth))
                    .await?
                    .check()?
                    .take::<Option<Answer>>(0)
            })
            .await?;
            released += changed(answer)?;
        }
        Ok(released)
    }
}

fn changed(answer: Option<Answer>) -> Result<u64, QuotaError> {
    let answer = answer.ok_or(QuotaError::HostQuotaUnavailable)?;
    match answer.answer.as_str() {
        "ok" => Ok(unsigned(answer.released.unwrap_or(0))),
        "not_yours" => Err(QuotaError::NotYours),
        "settled" => Err(QuotaError::Settled),
        "over" => Err(QuotaError::MoreThanClaimed),
        _ => Err(QuotaError::HostQuotaUnavailable),
    }
}
