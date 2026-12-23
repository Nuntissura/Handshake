use super::*;
use crate::model_runtime::cloud::member_enrollment::{CustodyObservation, InvitationLifecycle, Ticket};
use crate::model_runtime::cloud::secrets_vault::TestMemberRecipientVaultCustody;
use std::sync::Mutex;
use axum::{body::{to_bytes, Body}, http::{Request, StatusCode}, Router};
use crate::api::MountedRequestExt;
use crate::api::workspace_activation_readiness::{MountedApi, MountedApiState};
use crate::process_ledger::{
    production_process_sandbox_registry_async, LedgerDrainJoinOutcome, ProcessReclaimRuntime,
    ReclaimResourceScope,
};
use crate::storage::tests::{embedded_test_backend, EmbeddedTestBackend};
use crate::AccountBootstrapState;
use crate::model_runtime::cloud::secrets_vault::{OsKeychainSecretsVault, SecretsVault, SecretsVaultError};
use crate::swarm_orchestration::resource_scope::{AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution, OwnerAccountId, ResourceScope, WorkspaceScopeRef};
use crate::swarm_orchestration::model_lane::{ModelLaneLocusBinding, ModelLaneRecoveryState, ModelLaneRunCanonicalSet, ModelLaneRunRecord, ModelLaneStore, NewModelLaneRun};
use futures::FutureExt;
use serde_json::{json, Value};
use std::{ffi::OsString, future::Future, panic::AssertUnwindSafe, pin::Pin, sync::Arc, time::Duration};
use tokio::sync::{mpsc, RwLock};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Case<'a> = Pin<Box<dyn Future<Output = TestResult> + 'a>>;
const BOUND: Duration = Duration::from_secs(30);
const PRODUCER_OWNER_PASSWORD: &str = "isolated producer authority password without egress";

// Core LIB execution must be isolated from every other native-binding environment mutator.
struct Fixture {
    backend: Option<EmbeddedTestBackend>,
    bootstrap: AccountBootstrapState,
    router: Router,
    activation: mpsc::Receiver<crate::api::authority::WorkspaceActivationRequest>,
    mounted: MountedApiState,
    channel: String,
    previous_binding: Option<OsString>,
    binding_installed: bool,
    session: Option<Value>,
    extra_sessions: Vec<(String, String)>,
    logged_out_sessions: Vec<String>,
    session_exchange_uncertain: bool,
    workspace: Option<String>,
    runtime: Option<ProcessReclaimRuntime>,
    runtime_start_uncertain: bool,
    runtime_drained: bool,
    settlement: Option<tokio::task::JoinHandle<Result<(), (StatusCode, axum::Json<Value>)>>>,
    revocation: Option<tokio::task::JoinHandle<Result<(), ResourceAuthorityError>>>,
    revocation_uncertain: bool,
    prepared_latch: Option<Arc<ActivationPreparedTestLatch>>,
    original_operation: Option<Uuid>,
    activation_unsettled: bool,
    producer_run: Option<ProducerRunRecovery>,
    artifact_case: Option<registry_extraction_tests::ArtifactCaseState>,
    member_permit: Option<MemberPermitCase>,
    member_permit_failure: Option<&'static str>,
}


struct OwnedTestInvitation {
    vault: OsKeychainSecretsVault,
    reference: String,
}

impl OwnedTestInvitation {
    fn require_absent(&self) -> TestResult {
        match self.vault.get(&self.reference) {
            Err(SecretsVaultError::NoSecretForLane(key)) if key == self.reference => Ok(()),
            _ => Err("row 8 invitation-vault absence is unverified".into()),
        }
    }

    async fn retire(&self, storage: &SurrealStorage, ticket: Option<&Ticket>) -> TestResult {
        let secret = match self.vault.get(&self.reference) {
            Err(SecretsVaultError::NoSecretForLane(key)) if key == self.reference => return Ok(()),
            Ok(secret) => secret,
            Err(_) => return Err("row 8 invitation-vault readback is unverified".into()),
        };
        let ticket = ticket.ok_or("row 8 invitation credential has no retained writer")?;
        let original = ticket.original();
        let CustodyObservation::Completed(completed) = ticket.drain().await.observation else {
            return Err("row 8 invitation credential writer is unverified".into());
        };
        let descriptor = completed.descriptor();
        if original.intent.vault_namespace != self.vault.service_namespace()
            || original.intent.vault_reference != self.reference
            || original.intent.operation_id != descriptor.operation_id()
        {
            return Err("row 8 retained invitation identity differs".into());
        }
        let expected = MemberEnrollmentBindings::original(&enrollment::prepare_enrollment_plan(descriptor))
            .map_err(|_| "row 8 invitation binding is unverified")?;
        let response = storage.test_admin_query_bound(
            "SELECT * FROM member_enrollments WHERE id = $original LIMIT 2;".into(),
            MemberRecipientOriginalBinding { original: expected.enrollment.clone() },
        ).await.map_err(|_| "row 8 durable invitation query failed")?;
        let rows: Vec<MemberVaultStageRow> = super::super::decode_query_values(response, 0)
            .map_err(|_| "row 8 durable invitation projection failed")?;
        let [row] = rows.as_slice() else {
            return Err("row 8 durable invitation was not unique".into());
        };
        if row.vault_namespace != original.intent.vault_namespace || row.vault_reference != self.reference {
            return Err("row 8 durable invitation key identity differs".into());
        }
        let row = row.require_bound_original(descriptor, &expected)
            .map_err(|_| "row 8 durable original descriptor differs")?;
        let projection = recipient_crypto::OriginalInvitationRow {
            operation_id: descriptor.operation_id(),
            descriptor_hex: &row.descriptor_hex,
            descriptor_sha256: &row.descriptor_sha256,
            account_id: descriptor.staged().account_id(),
            principal_id: descriptor.staged().principal_id(),
            access_space_id: descriptor.staged().access_space_id(),
            account_name: &row.account_name,
            token_digest_hex: &row.token_digest,
            purpose: &row.purpose,
            issued_at: enrollment_time(&row.issued_at).map_err(|_| "row 8 invitation date is unverified")?,
            expires_at: enrollment_time(&row.expires_at).map_err(|_| "row 8 invitation expiry is unverified")?,
            status: &row.status,
        };
        let binding = recipient_crypto::bind_original(descriptor, &projection, &self.reference)
            .map_err(|_| "row 8 original invitation binding is unverified")?;
        recipient_crypto::verify_presented(&binding, secret.as_str(), &row.purpose, descriptor.operation_id())
            .map_err(|_| "row 8 invitation-vault material differs from the original")?;
        drop(secret);
        self.vault.delete(&self.reference)
            .map_err(|_| "row 8 owned invitation-vault retirement failed")?;
        self.require_absent()
    }
}

#[derive(Clone, Copy)]
enum MemberPermitInstallerOutcome {
    AwaitingReturn,
    Acknowledged,
    ReturnedError,
}

#[derive(Clone)]
struct MemberPermitSubmission {
    binding: MemberRecipientPermitBinding,
    outcome: MemberPermitInstallerOutcome,
}

struct MemberPermitCase {
    invitations: InvitationLifecycle,
    invitation_vault: Option<OwnedTestInvitation>,
    ticket: Option<Ticket>,
    delivery: Option<Arc<MemberInvitationDeliveryFrame>>,
    recipient_vault: Option<TestMemberRecipientVaultCustody>,
    installation: Arc<Mutex<Option<MemberPermitSubmission>>>,
}

impl MemberPermitCase {
    fn new() -> Self {
        Self {
            invitations: InvitationLifecycle::new(),
            invitation_vault: None,
            ticket: None,
            delivery: None,
            recipient_vault: None,
            installation: Arc::new(Mutex::new(None)),
        }
    }

    async fn durable_invitation_stage(storage: &SurrealStorage, operation: Uuid) -> &'static str {
        #[derive(surrealdb::types::SurrealValue)]
        struct Stage { vault_issue_state: Option<String> }

        let lookup = OriginalVaultLookup {
            enrollment: RecordId::new("member_enrollments", operation.to_string()),
        };
        let read = storage.test_admin_query_bound(
            "SELECT vault_issue_state FROM $enrollment;".into(), lookup,
        );
        let Ok(Ok(response)) = tokio::time::timeout(BOUND, read).await else { return "unreadable"; };
        let rows = super::super::decode_query_values::<Stage>(response, 0);
        match rows.as_deref() {
            Ok([]) => "absent",
            Ok([row]) => match row.vault_issue_state.as_deref() {
                Some("reserved") => "reserved",
                Some("preparing") => "preparing",
                Some("write_started") => "write_started",
                Some("bound") => "bound",
                _ => "unsupported",
            },
            Ok(_) => "unsupported",
            Err(_) => "unreadable",
        }
    }

    async fn cleanup(&self, storage: &SurrealStorage) -> TestResult<Option<&'static str>> {
        let (invitation_settled, delivery_join_failed, login, exchange) = tokio::join!(
            self.invitations.drain(),
            async {
                match &self.delivery {
                    Some(delivery) => delivery.drain_worker().await.is_err(),
                    None => false,
                }
            },
            storage.drain_member_password_login_operations(),
            storage.drain_member_session_exchange_operations(),
        );
        if login.is_err() || exchange.is_err() {
            return Err("row 8 original work remains unsettled; retain the owned fixture".into());
        }
        // A refusal can be settled, so the reason of the writer is printed in both cases.
        if let Some(ticket) = &self.ticket {
            if let CustodyObservation::Unknown { worker: Some(worker), .. } = ticket.drain().await.observation {
                if worker.joined {
                    use std::io::Write;
                    let operation = ticket.original().intent.operation_id;
                    let stage = if storage.transaction_settlement_pending(operation) {
                        "transaction_unsettled"
                    } else {
                        Self::durable_invitation_stage(storage, operation).await
                    };
                    let writer = ticket.inspect_writer_failure(writer_failure_category)
                        .unwrap_or_else(|| "unobserved".to_owned());
                    let _ = writeln!(std::io::stderr(),
                        "row 8 joined invitation writer durable_stage={stage} deadline_exceeded={} {writer}",
                        worker.deadline_exceeded);
                }
            }
        }
        if !invitation_settled {
            let installation_started = self.installation
                .lock().unwrap_or_else(|error| error.into_inner()).is_some();
            if let (Some(ticket), None, false) = (&self.ticket, &self.delivery, installation_started) {
                let observation = ticket.drain().await.observation;
                let original = ticket.original();
                let failure = match &observation {
                    CustodyObservation::Unknown { worker: Some(worker), admission_failure: None }
                        if worker.joined && worker.worker_finished_at.is_some() =>
                    {
                        Some("row 8 invitation writer joined without a recovered original; store preserved")
                    }
                    CustodyObservation::Completed(completed)
                        if completed.worker_finished_at() > original.original_deadline =>
                    {
                        Some("row 8 invitation writer finished after its original deadline; store preserved")
                    }
                    _ => None,
                };
                if failure.is_some()
                    && !storage.transaction_settlement_pending(original.intent.operation_id)
                {
                    return Ok(failure);
                }
            }
            return Err("row 8 original work remains unsettled; retain the owned fixture".into());
        }
        let submission = self.installation.lock().unwrap_or_else(|error| error.into_inner()).clone();
        if let Some(submission) = submission {
            let readback = read_member_permits(storage, submission.binding.a_auth.clone(), submission.binding.permit.clone()).await;
            let reconciled = match &readback {
                Ok(rows) => matches!(rows.as_slice(), [row] if permit_matches(row, &submission.binding)),
                Err(_) => false,
            };
            if !reconciled {
                return match submission.outcome {
                    MemberPermitInstallerOutcome::AwaitingReturn => Err(
                        "row 8 interrupted installer settlement is unverified; retain the owned fixture".into(),
                    ),
                    MemberPermitInstallerOutcome::Acknowledged => Ok(Some(
                        "row 8 acknowledged permit could not be canonically verified; store preserved",
                    )),
                    MemberPermitInstallerOutcome::ReturnedError => Ok(Some(
                        "row 8 failed installer could not be canonically reconciled; store preserved",
                    )),
                };
            }
        }
        if let Some(vault) = &self.recipient_vault {
            if vault.retire().await.is_err() {
                return Ok(Some("row 8 recipient-vault retirement is unverified; store preserved"));
            }
        }
        if let Some(vault) = &self.invitation_vault {
            if vault.retire(storage, self.ticket.as_ref()).await.is_err() {
                return Ok(Some("row 8 invitation-vault retirement is unverified; store preserved"));
            }
        }
        Ok(delivery_join_failed.then_some("row 8 invitation delivery worker failed; store preserved"))
    }
}

#[derive(surrealdb::types::SurrealValue)]
struct MemberPermitReadback {
    id: RecordId,
    attempt: String,
    key_id: String,
    a_auth: RecordId,
    a_jti: String,
    state: String,
    phc: String,
    prior_revision: i64,
    original: RecipientObject,
    account_before: RecipientObject,
    principal_before: RecipientObject,
    space_before: RecipientObject,
}

impl MemberPermitReadback {
    fn matches_identity(&self, binding: &MemberRecipientPermitBinding) -> bool {
        self.id == binding.permit && self.attempt == binding.attempt
            && self.key_id == binding.key_id && self.a_auth == binding.a_auth && self.a_jti == binding.a_jti
            && self.state == "prepared" && self.phc == binding.phc && self.prior_revision == binding.prior_revision
    }
}

fn permit_matches(row: &RecipientObject, binding: &MemberRecipientPermitBinding) -> bool {
    let Ok(row) = member_recipient_decode::<MemberPermitReadback>(row.clone()) else { return false; };
    row.matches_identity(binding) && row.original == binding.original && row.account_before == binding.account_before
        && row.principal_before == binding.principal_before && row.space_before == binding.space_before
}

#[derive(surrealdb::types::SurrealValue)]
struct MemberPermitSelector {
    original: RecordId,
    permit: RecordId,
}

// Content-free row 8 writer category: Stop variant, failing Account step count,
// error type, static fault literal and any schema THROW code (HSK-*). Never
// renders record ids, tokens, descriptors or engine message bodies.
fn writer_failure_category(
    stop: Option<crate::model_runtime::cloud::member_enrollment::Stop>,
    account: Option<(usize, &(dyn std::error::Error + Send + Sync + 'static))>,
) -> String {
    use crate::model_runtime::cloud::member_enrollment::Stop;
    let stop = match stop {
        None => "none",
        Some(Stop::InvalidOriginal) => "invalid_original",
        Some(Stop::Conflict) => "conflict",
        Some(Stop::Unknown) => "unknown",
        Some(Stop::CancelledOrExpired) => "cancelled_or_expired",
        Some(Stop::LockUnavailable) => "lock_unavailable",
        Some(Stop::EntropyUnavailable) => "entropy_unavailable",
    };
    let Some((step, error)) = account else {
        return format!("writer_stop={stop} account_step=none");
    };
    format!("writer_stop={stop} account_step={step} {}", error_category(error))
}

// Content-free category for any retained row 8 error: error type, static
// InvalidInput/fault literal and any schema THROW code (HSK-*) in its chain.
fn error_category(error: &(dyn std::error::Error + 'static)) -> String {
    let kind = if let Some(io) = error.downcast_ref::<std::io::Error>() {
        if io.kind() == std::io::ErrorKind::InvalidData {
            format!("account_fault:{io}")
        } else {
            "io".to_owned()
        }
    } else if let Some(authority) = error.downcast_ref::<ResourceAuthorityError>() {
        match authority {
            ResourceAuthorityError::Storage(_) => "resource_authority:storage".to_owned(),
            ResourceAuthorityError::InvalidInput(reason) => format!("resource_authority:invalid_input:{reason}"),
            ResourceAuthorityError::Denied { .. } => "resource_authority:denied".to_owned(),
            ResourceAuthorityError::Entropy(_) => "resource_authority:entropy".to_owned(),
        }
    } else if error.downcast_ref::<SurrealStorageError>().is_some() {
        "storage".to_owned()
    } else if error.downcast_ref::<OriginalAccountDeadlineError>().is_some() {
        "deadline".to_owned()
    } else {
        "other".to_owned()
    };
    let mut code = None;
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let (None, Some(level)) = (code.as_ref(), current) {
        let text = level.to_string();
        if let Some(start) = text.find("HSK-") {
            let token: String = text[start..].chars()
                .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '-')
                .collect();
            code = Some(token);
        }
        current = level.source();
    }
    format!("account_error={kind} schema_code={}", code.as_deref().unwrap_or("none"))
}

async fn read_member_permits(storage: &SurrealStorage, original: RecordId, permit: RecordId) -> TestResult<Vec<RecipientObject>> {
    let response = storage.test_admin_query_bound(
        "SELECT id, attempt, key_id, a_auth, a_jti, state, phc, prior_revision,
                original, account_before, principal_before, space_before
         FROM member_enrollment_redemption_permits WHERE a_auth = $original OR id = $permit LIMIT 2;".into(),
        MemberPermitSelector { original, permit },
    ).await.map_err(|_| "row 8 durable permit query failed")?;
    super::super::decode_query_values(response, 0)
        .map_err(|_| "row 8 durable permit projection failed".into())
}

#[derive(surrealdb::types::SurrealValue)]
struct OwnerConfirmationSelector {
    receipt_key: String,
}

#[derive(surrealdb::types::SurrealValue)]
struct OwnerConfirmationReceipt {
    source_component: String,
    event_type: String,
    aggregate_id: String,
    phase: String,
    result: String,
    operation_id: String,
    first_workspace_operation_id: String,
    administration_resource_id: String,
}

type ProducerRunInvocation = Pin<Box<dyn Future<Output = ProducerRunCompletion>>>;

struct ProducerRunRecovery {
    capture: Arc<ProducerSourceFactsCapture>,
    expected: NewModelLaneRun,
    baseline: ModelLaneRunCanonicalSet,
    canonical: Option<ModelLaneRunCanonicalSet>,
    invocation: Option<ProducerRunInvocation>,
    outcome: Option<ProducerRunCompletion>,
    transaction_acknowledged: bool,
    panic_payload: Option<Box<dyn std::any::Any + Send>>,
}

#[derive(surrealdb::types::SurrealValue)]
struct OpenRows {
    runtime: Uuid, account: String, principal: String, session_record: String, space: String, workspace: String,
}

impl Fixture {
    async fn open() -> TestResult<Self> {
        let backend = embedded_test_backend().await?;
        let bootstrap = AccountBootstrapState::new(
            backend.database.clone(), backend.storage.clone(),
            Arc::new(crate::capabilities::CapabilityRegistry::new()),
        );
        let (tx, activation) = mpsc::channel(4);
        let mounted = Arc::new(RwLock::new(None));
        let router = crate::api::authority::bootstrap_routes(bootstrap.clone(), tx)
            .merge(crate::api::workspaces::bootstrap_routes(bootstrap.clone()))
            .layer(axum::Extension(mounted.clone()));
        Ok(Self {
            backend: Some(backend), bootstrap, router, activation, mounted,
            channel: hex::encode(Sha256::digest(Uuid::now_v7().as_bytes())),
            previous_binding: None, binding_installed: false, session: None, extra_sessions: Vec::new(),
            logged_out_sessions: Vec::new(),
            session_exchange_uncertain: false,
            workspace: None, runtime: None, runtime_start_uncertain: false, runtime_drained: false,
            settlement: None, revocation: None, revocation_uncertain: false,
            prepared_latch: None, original_operation: None,
            activation_unsettled: false, producer_run: None, artifact_case: None,
            member_permit: None, member_permit_failure: None,
        })
    }

    async fn authenticate(&mut self) -> TestResult {
        let path = self.backend.as_ref().unwrap().data_dir.join("producer-native-binding.json");
        std::fs::write(&path, serde_json::to_vec(
            &crate::api::stage::current_process_native_session_binding(&self.channel),
        )?)?;
        self.previous_binding = std::env::var_os("HANDSHAKE_STAGE_BINDING_FILE");
        std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", path);
        self.binding_installed = true;
        let credentials = json!({
            "account_name": "isolated producer authority operator",
            "password": PRODUCER_OWNER_PASSWORD,
        });
        let (status, setup) = self.http("POST", "/authority/setup", None, credentials.clone()).await?;
        assert_eq!(status, StatusCode::OK, "{setup}");
        let (status, login) = self.http("POST", "/authority/login", None, credentials).await?;
        assert_eq!(status, StatusCode::OK, "{login}");
        self.session_exchange_uncertain = true;
        let (status, session) = self.http("POST", "/authority/session", None, json!({
            "account_id": field(&login, "account_id")?,
            "principal_id": field(&login, "principal_id")?,
            "access_space_id": field(&login, "access_space_id")?,
            "authentication_token": field(&login, "token")?,
        })).await?;
        assert_eq!(status, StatusCode::OK, "{session}");
        self.session = Some(session);
        self.session_exchange_uncertain = false;
        let actual = self.bootstrap.surreal.authenticate_local_session(
            self.token(), &self.channel_hash(),
        ).await?;
        assert_eq!(actual.session_id, field(self.session.as_ref().unwrap(), "session_id")?);
        self.workspace = Some(self.create_workspace().await?);
        Ok(())
    }

    fn token(&self) -> &str { self.session.as_ref().unwrap()["session_token"].as_str().unwrap() }
    fn channel_hash(&self) -> String { sha256_hex(self.channel.as_bytes()) }
    fn credentials(&self) -> RoleAuthorityAuthInput {
        RoleAuthorityAuthInput::new(self.token().to_owned(), self.channel_hash())
    }
    fn request(&self, workspace: &str, capability: &str, action: ResourceAction) -> AuthorizationRequest {
        AuthorizationRequest {
            session_token: self.token().to_owned(), channel_binding_hash: Some(self.channel_hash()),
            capability_id: capability.to_owned(), resource_kind: ResourceKind::Workspace,
            external_resource_id: workspace.to_owned(), action,
        }
    }
    async fn http(&self, method: &str, path: &str, token: Option<&str>, value: Value)
        -> TestResult<(StatusCode, Value)>
    {
        http(&self.router, &self.channel, method, path, token, value).await
    }
    async fn create_workspace(&self) -> TestResult<String> {
        let (status, value) = self.http("POST", "/workspaces", Some(self.token()),
            json!({"name": format!("isolated-{}", Uuid::now_v7())})).await?;
        assert_eq!(status, StatusCode::CREATED, "{value}");
        Ok(field(&value, "id")?.to_owned())
    }
    async fn another_durable_session(&mut self) -> TestResult<String> {
        let (status, credential) = self.http("POST", "/authority/login", None, json!({
            "account_name": "isolated producer authority operator",
            "password": PRODUCER_OWNER_PASSWORD,
        })).await?;
        assert_eq!(status, StatusCode::OK, "{credential}");
        self.session_exchange_uncertain = true;
        let (status, issued) = self.http("POST", "/authority/session", None, json!({
            "account_id": field(&credential, "account_id")?, "principal_id": field(&credential, "principal_id")?,
            "access_space_id": field(&credential, "access_space_id")?, "authentication_token": field(&credential, "token")?,
        })).await?;
        assert_eq!(status, StatusCode::OK, "{issued}");
        let token = field(&issued, "session_token")?.to_owned();
        let session_id = field(&issued, "session_id")?.to_owned();
        self.extra_sessions.push((token.clone(), session_id));
        self.session_exchange_uncertain = false;
        assert_ne!(field(&issued, "session_id")?, field(self.session.as_ref().unwrap(), "session_id")?);
        self.bootstrap.surreal.authenticate_local_session(&token, &self.channel_hash()).await?;
        Ok(token)
    }

    async fn member_enrollment_issuer(&mut self, workspace: &str) -> TestResult<(String, RoleAuthorityAuthInput)> {
        let confirmation = Uuid::now_v7();
        let (status, credential) = self.http(
            "POST", "/authority/member-enrollment-administrator/confirmation", Some(self.token()),
            json!({
                "operation_id": confirmation,
                "first_workspace_operation_id": workspace,
                "parent_workspace_external_id": workspace,
                "lifetime": {"mode": "no_expiry"},
                "password": PRODUCER_OWNER_PASSWORD,
            }),
        ).await.map_err(|_| "row 8 Owner confirmation request failed")?;
        assert_eq!(status, StatusCode::OK, "row 8 Owner confirmation failed");

        let session_input = json!({
            "account_id": field(&credential, "account_id")?,
            "principal_id": field(&credential, "principal_id")?,
            "access_space_id": field(&credential, "access_space_id")?,
            "authentication_token": field(&credential, "token")?,
        });
        drop(credential);
        self.session_exchange_uncertain = true;
        let (status, issued) = self.http("POST", "/authority/session", None, session_input)
            .await.map_err(|_| "row 8 administrator exchange request failed")?;
        assert_eq!(status, StatusCode::OK, "row 8 administrator exchange failed");
        let token = field(&issued, "session_token")?.to_owned();
        let session_id = field(&issued, "session_id")?.to_owned();
        self.extra_sessions.push((token.clone(), session_id));
        self.session_exchange_uncertain = false;
        drop(issued);


        let response = self.bootstrap.surreal.test_admin_query_bound(
            "SELECT source_component, event_type, aggregate_id,
                    payload.phase AS phase, payload.result AS result,
                    payload.operation_id AS operation_id,
                    payload.first_workspace_operation_id AS first_workspace_operation_id,
                    payload.administration_resource_id AS administration_resource_id
             FROM kernel_event_ledger WHERE idempotency_key = $receipt_key LIMIT 2;".into(),
            OwnerConfirmationSelector { receipt_key: format!("first-owner-confirmation:{confirmation}") },
        ).await.map_err(|_| "row 8 canonical Owner confirmation query failed")?;
        let events: Vec<OwnerConfirmationReceipt> = super::super::decode_query_values(response, 0)
            .map_err(|_| "row 8 canonical Owner confirmation projection failed")?;
        let [event] = events.as_slice() else {
            return Err("row 8 canonical Owner confirmation was not unique".into());
        };
        let owner_account = field(self.session.as_ref().unwrap(), "account_id")?;
        assert!(event.source_component == "local_account_authority"
            && event.event_type == "LOCAL_ACCOUNT_SETUP"
            && event.aggregate_id == owner_account
            && event.phase == "confirmation"
            && event.result == "allow"
            && event.operation_id == confirmation.to_string()
            && event.first_workspace_operation_id == workspace,
            "row 8 canonical confirmation does not identify the original successful Owner operation");
        Ok((event.administration_resource_id.clone(), RoleAuthorityAuthInput::new(token, self.channel_hash())))
    }

    async fn observe(&self, operation: Uuid) -> TestResult<(StatusCode, Value)> {
        self.http("GET", &format!("/authority/workspaces/{}/activation/{operation}",
            self.workspace.as_ref().unwrap()), Some(self.token()), Value::Null).await
    }
    async fn canonical(&self, operation: Uuid) -> TestResult<Value> {
        self.bootstrap.surreal.read_activation_and_publish(
            self.token(), &self.channel_hash(), operation, self.workspace.as_ref().unwrap(),
            &self.bootstrap.capability_registry, |observation| {
                Ok(match observation.outcome {
                    None => Value::Null,
                    Some(stored) => json!({
                        "envelope": stored.envelope(),
                        "result": stored.applied().map(|applied| applied.result()),
                        "witness": stored.applied().map(|applied| applied.publication_witness()),
                    }),
                })
            },
        ).await.map_err(|error| match error {
            ActivationObservationError::Authentication => "canonical authenticated read: authentication failed".into(),
            ActivationObservationError::NotFound => "canonical authenticated read: activation not found".into(),
            ActivationObservationError::Unavailable => "canonical authenticated read: activation unavailable".into(),
        })
    }
    async fn start_runtime(&mut self, request: &crate::api::authority::WorkspaceActivationRequest) -> TestResult {
        let exact = request.scope().exact();
        let reclaim = ReclaimResourceScope::try_from_stored(
            &exact.owner_account_id.to_string(), &exact.actor_principal_id.to_string(),
            &exact.authenticated_session_id.to_string(), exact.workspace_id.as_str(),
            &exact.access_space_id.to_string(),
        )?;
        self.runtime_start_uncertain = true;
        let runtime = ProcessReclaimRuntime::production(
            self.bootstrap.surreal.clone(), reclaim, None,
            production_process_sandbox_registry_async().await?,
            format!("producer-authority-{}", Uuid::now_v7()), BOUND,
        ).await?;
        self.runtime = Some(runtime);
        self.runtime_drained = false;
        self.runtime_start_uncertain = false;
        Ok(())
    }
    async fn assert_zero_open_rows(&self, runtime: &ProcessReclaimRuntime) -> TestResult {
        let session = self.session.as_ref().unwrap();
        let bindings = OpenRows {
            runtime: runtime.runtime_instance().instance_id,
            account: field(session, "account_id")?.into(),
            principal: field(session, "principal_id")?.into(),
            session_record: field(session, "session_id")?.into(),
            space: field(session, "access_space_id")?.into(),
            workspace: self.workspace.clone().unwrap(),
        };
        let count = self.bootstrap.surreal.with_data_operation(move |database| Box::pin(async move {
            database.query_first::<i64, _>(
                "RETURN array::len(SELECT VALUE id FROM kernel_process_lifecycle WHERE stopped_at = NONE AND owner_runtime_instance_id = $runtime AND owner_account_id = $account AND actor_principal_id = $principal AND authenticated_session_id = $session_record AND access_space_id = $space AND workspace_id = $workspace);",
                bindings,
            ).await
        })).await?.ok_or("missing independent exact-scope open-row result")?;
        assert_eq!(count, 0, "original runtime still owns open exact-scope lifecycle rows");
        Ok(())
    }
    fn producer_scope(capture: &ProducerSourceFactsCapture, source_index: usize) -> TestResult<ResourceScope> {
        let source = capture.sources.get(source_index).ok_or("missing original producer source")?;
        let decision = &source.decision;
        Ok(ResourceScope::new(
            OwnerAccountId::from_uuid(Uuid::parse_str(&decision.account_id)?),
            ActorPrincipalId::from_uuid(Uuid::parse_str(&decision.principal_id)?),
        )
        .with_session(AuthenticatedSessionRef::from_uuid(Uuid::parse_str(&decision.session_id)?))
        .with_access_space(AccessSpaceRef::from_uuid(Uuid::parse_str(&decision.access_space_id)?))
        .with_workspace(WorkspaceScopeRef::new(source.request.external_resource_id.clone())?))
    }

    fn producer_store(&self, capture: &ProducerSourceFactsCapture, source_index: usize) -> TestResult<ModelLaneStore> {
        Ok(ModelLaneStore::new_scoped_with_lifecycle(
            self.bootstrap.surreal.clone(), Self::producer_scope(capture, source_index)?, capture.lifecycle.clone(),
        ))
    }

    // Two grants of one capture stay in request order; an invalid request is refused.
    async fn check_producer_captures(&self, second: &str) -> TestResult {
        let requests = vec![
            self.request(self.workspace.as_ref().unwrap(), "fs.read", ResourceAction::Read),
            self.request(second, "fs.write", ResourceAction::Create),
        ];
        let operation = Uuid::now_v7();
        let captured = self.bootstrap.surreal.capture_producer_source_facts(
            operation, &self.bootstrap.capability_registry, self.credentials(), requests.clone(),
        ).await?;
        assert_eq!(captured.operation_id, operation);
        assert_eq!(captured.sources.len(), 2);
        assert_ne!(captured.sources[0].authority.resource_id, captured.sources[1].authority.resource_id);
        for (source, request) in captured.sources.iter().zip(&requests) {
            assert_eq!(&source.request, request);
            assert_eq!(source.authority.session_id, RecordId::new("authenticated_sessions", captured.session.session_id.clone()));
            assert_eq!(source.authority.account_id, RecordId::new("local_accounts", captured.session.identity.account_id.clone()));
            assert_eq!(source.authority.delegation_chain, captured.session.delegation_chain);
            assert!(!source.decision.grant_id.is_empty());
            assert_eq!(source.authority.grant_id, RecordId::new("resource_grants", source.decision.grant_id.clone()));
        }
        self.bootstrap.surreal.revalidate_producer_source_facts(&captured).await?;
        drop(captured);
        assert!(self.bootstrap.surreal.capture_producer_source_facts(
            Uuid::now_v7(), &self.bootstrap.capability_registry, self.credentials(), vec![],
        ).await.is_err());
        for mut request in requests {
            request.capability_id = "ungranted.producer.capability".into();
            assert!(self.bootstrap.surreal.capture_producer_source_facts(
                Uuid::now_v7(), &self.bootstrap.capability_registry, self.credentials(), vec![request],
            ).await.is_err());
        }
        let mut mixed = self.request(second, "fs.read", ResourceAction::Read);
        mixed.session_token = Uuid::now_v7().to_string();
        assert!(self.bootstrap.surreal.capture_producer_source_facts(
            Uuid::now_v7(), &self.bootstrap.capability_registry, self.credentials(), vec![mixed],
        ).await.is_err());
        let foreign = self.request(&Uuid::now_v7().to_string(), "fs.read", ResourceAction::Read);
        assert!(self.bootstrap.surreal.capture_producer_source_facts(
            Uuid::now_v7(), &self.bootstrap.capability_registry, self.credentials(), vec![foreign],
        ).await.is_err());
        Ok(())
    }

    async fn capture_producer_pair(&self, operation: Uuid, workspace: &str) -> TestResult<Arc<ProducerSourceFactsCapture>> {
        Ok(Arc::new(self.bootstrap.surreal.capture_producer_source_facts(
            operation, &self.bootstrap.capability_registry, self.credentials(),
            vec![
                self.request(workspace, "fs.write", ResourceAction::Create),
                self.request(workspace, "fs.read", ResourceAction::Read),
            ],
        ).await?))
    }

    fn producer_run_input(capture: &ProducerSourceFactsCapture, second: &str) -> NewModelLaneRun {
        let session_id = capture.session.session_id.clone();
        let run_id = capture.operation_id.to_string();
        NewModelLaneRun {
            engine_profile: None,
            run_id: run_id.clone(), trace_id: run_id.clone(), run_span_id: run_id.clone(),
            coordinator_session_id: session_id.clone(), routing_policy: "RoundRobin".into(),
            context_bundle_id: second.to_owned(), lane_ids: vec![format!("{run_id}-lane")],
            event_ledger_stream_id: run_id.clone(), artifact_namespace: run_id.clone(),
            projection_plan_ref: None, consent_receipt_ref: None,
            work_packet_id: Some("producer-authority-fixture".into()),
            micro_task_id: Some("existing-create-consumer".into()),
            task_board_id: Some("producer-authority-fixture".into()),
            owner_session: session_id.clone(), idempotency_key: run_id.clone(),
            replay_order_key: run_id.clone(), replay_after_event_ledger_seq: None,
            recovery_state: ModelLaneRecoveryState::Restartable, failstate_code: None,
            reason_ref: None, recovery_hint_ref: None,
            locus_binding: Some(ModelLaneLocusBinding {
                work_packet_id: "producer-authority-fixture".into(),
                micro_task_id: "existing-create-consumer".into(),
                task_board_id: Some("producer-authority-fixture".into()),
                coordinator_session_id: session_id.clone(), session_id: session_id.clone(),
                model_session_id: session_id.clone(), owner_session: session_id,
                locus_binding_ref: run_id.clone(),
            }),
            memory_pack_ref: run_id.clone(), memory_pack_hash: sha256_hex(run_id.as_bytes()),
            determinism_mode: "deterministic".into(), budget_summary_ref: run_id.clone(),
            selected_model_id: None, candidate_model_ids: vec!["producer-authority-fixture-model".into()],
            procedural_review_status: "pending".into(), truncation_warning_ref: None,
            rejection_reason_refs: Vec::new(),
        }
    }

    // The guards are in place before the callback is built and at its first poll, and gone afterwards.
    // A guard needs a stored run, so this stores a second one; `expected` itself stays unstored.
    async fn check_producer_callback_guards(
        &self, current: &Arc<ProducerSourceFactsCapture>, expected: &NewModelLaneRun, second: &str,
    ) -> TestResult {
        let storage = self.bootstrap.surreal.clone();
        // A store has authority only over a scope that is registered as active; creating a workspace does not do that.
        current.lifecycle.register_active(
            ExactResourceScopeAttribution::try_from_resource_scope(&Self::producer_scope(current, 0)?)?,
        )?;
        let store = self.producer_store(current, 0)?;
        let (authority, subject) = storage.producer_source_run_authority(
            current, 0, &store, ResourceAction::Create,
        ).await?;
        let decision = &current.sources[0].decision;
        let scope = crate::storage::surreal::ModelLaneScope {
            owner_account_id: decision.account_id.clone(),
            actor_principal_id: decision.principal_id.clone(),
            authenticated_session_id: decision.session_id.clone(),
            access_space_id: decision.access_space_id.clone(),
            workspace_id: second.to_owned(),
        };
        let provider = crate::storage::surreal::model_lane::SurrealModelLaneStore::initialize(
            storage.clone(),
        ).await?;
        let run_id = Uuid::now_v7().to_string();
        let guarded = NewModelLaneRun {
            run_id: run_id.clone(), event_ledger_stream_id: run_id.clone(), idempotency_key: run_id.clone(),
            ..expected.clone()
        };
        crate::storage::surreal::with_model_lane_subject(subject.clone(), storage.with_record_user_scope(
            authority.clone(), store.record_run(guarded),
        )).await?;
        assert!(provider.observe_current_context_guards().is_none());
        let callback_provider = provider.clone();
        crate::storage::surreal::with_model_lane_subject(subject, storage.with_record_user_scope(
            authority,
            provider.with_context_bundle_transaction(
                crate::storage::surreal::ContextCoordinationPurpose::ArtifactBinding,
                run_id, Vec::new(), scope,
                move || {
                    let constructed = callback_provider.observe_current_context_guards()
                        .expect("production guards must precede callback future construction");
                    assert!(constructed.belongs_to(&callback_provider));
                    async move {
                        let polled = callback_provider.observe_current_context_guards()
                            .expect("production guards must remain installed at first poll");
                        assert!(polled.belongs_to(&callback_provider));
                        assert!(constructed.same_guards_and_owner(&polled));
                        drop(polled);
                        drop(constructed);
                        Ok::<(), SurrealStorageError>(())
                    }
                },
            ),
        )).await?;
        assert!(provider.observe_current_context_guards().is_none());
        Ok(())
    }

    async fn producer_run_baseline(
        &self, capture: &Arc<ProducerSourceFactsCapture>, store: &ModelLaneStore, expected: &NewModelLaneRun,
    ) -> TestResult<ModelLaneRunCanonicalSet> {
        let baseline = self.bootstrap.surreal.replay_producer_source_run(capture, 1, store, expected).await?;
        if baseline.run.is_some() {
            return Err("original producer run already exists before its Create invocation".into());
        }
        Ok(baseline)
    }

    async fn start_producer_run(
        &mut self,
        capture: Arc<ProducerSourceFactsCapture>,
        expected: NewModelLaneRun,
    ) -> TestResult {
        if self.producer_run.is_some() {
            return Err("original producer operation still owns the fixture".into());
        }
        let store = self.producer_store(&capture, 0)?;
        let storage = self.bootstrap.surreal.clone();
        let baseline = self.producer_run_baseline(&capture, &store, &expected).await?;
        let worker_capture = Arc::clone(&capture);
        let input = expected.clone();
        let invocation = Box::pin(async move {
            storage.record_producer_source_run(&worker_capture, 0, store, input).await
        });
        // Own the original future and fence before its first poll. A canceled
        // borrowing phase leaves both here for the same fixture's cleanup.
        self.producer_run = Some(ProducerRunRecovery {
            capture, expected, baseline, canonical: None, invocation: Some(invocation), outcome: None,
            transaction_acknowledged: false, panic_payload: None,
        });
        Ok(())
    }

    async fn await_producer_run(&mut self) -> TestResult {
        let recovery = self.producer_run.as_mut().ok_or("missing original producer operation")?;
        if recovery.panic_payload.is_some() {
            return Err("original producer invocation panicked; retain complete fixture".into());
        }
        if let Some(invocation) = recovery.invocation.as_mut() {
            let result = AssertUnwindSafe(invocation).catch_unwind().await;
            // No await separates receipt of the original outcome from custody.
            // A caught panic consumes this invocation too; never poll it again.
            match result {
                Ok(outcome) => recovery.outcome = Some(outcome),
                Err(payload) => recovery.panic_payload = Some(payload),
            }
            recovery.invocation = None;
            if recovery.panic_payload.is_some() {
                return Err("original producer invocation panicked; retain complete fixture".into());
            }
        }
        Ok(())
    }

    fn compare_producer_canonical_set(
        recovery: &ProducerRunRecovery,
        observed: &ModelLaneRunCanonicalSet,
        committed: Option<&ModelLaneRunRecord>,
    ) {
        let baseline = &recovery.baseline;
        // This fixture creates only Runs. Nonzero runtime families, including
        // any lease state or orphan, cannot be accepted as unchanged cleanup.
        assert_eq!([
            baseline.lanes.len(), baseline.messages.len(), baseline.checkpoints.len(),
            baseline.recovery_events.len(), baseline.leases.len(),
        ], [0; 5], "original scope baseline has unresolved runtime records; retain complete fixture");
        assert_eq!([
            observed.lanes.len(), observed.messages.len(), observed.checkpoints.len(),
            observed.recovery_events.len(), observed.leases.len(),
        ], [0; 5], "original scope has unresolved runtime records; retain complete fixture");
        match committed {
            Some(committed) => {
                let run = observed.run.as_ref().expect("committed original run is missing");
                assert_eq!(run.inner, recovery.expected);
                assert_eq!(run, committed);
                assert!(!run.event_ledger_event_id.is_empty());
            }
            None => assert!(observed.run.is_none(), "failed invocation has an observed target run; retain complete fixture"),
        }
        // Every full raw row in all six families remains in these snapshots,
        // including unmatched rows and every lease state. Remove only the one
        // genuine returned Run when comparing a successful Create's delta.
        let target_rows = observed.scope_records.iter().filter(|(kind, row)| {
            committed.is_some() && kind.as_str() == "run"
                && row.aggregate_id == recovery.expected.run_id && row.run_id == recovery.expected.run_id
        }).collect::<Vec<_>>();
        assert_eq!(target_rows.len(), usize::from(committed.is_some()));
        if let Some(committed) = committed {
            assert_eq!(target_rows[0].1.event_id, committed.event_ledger_event_id);
            assert_eq!(target_rows[0].1.event_seq, committed.event_ledger_seq);
        }
        let prior_rows = observed.scope_records.iter().filter(|row| !target_rows.contains(row)).collect::<Vec<_>>();
        assert_eq!(prior_rows.len(), baseline.scope_records.len());
        for row in &baseline.scope_records {
            assert_eq!(prior_rows.iter().filter(|candidate| **candidate == row).count(),
                baseline.scope_records.iter().filter(|candidate| *candidate == row).count(),
                "canonical scope records changed outside the original Create delta");
        }
        assert_eq!(observed.other_runs.len(), baseline.other_runs.len());
        assert_eq!(observed.lanes.len(), baseline.lanes.len());
        assert_eq!(observed.messages.len(), baseline.messages.len());
        assert_eq!(observed.checkpoints.len(), baseline.checkpoints.len());
        assert_eq!(observed.recovery_events.len(), baseline.recovery_events.len());
        assert_eq!(observed.leases.len(), baseline.leases.len());
        let expected_event = committed.map(|run| run.event_ledger_event_id.as_str());
        let new_events = observed.ordered_ledger.iter().filter(|entry| Some(entry.event_id.as_str()) == expected_event)
            .collect::<Vec<_>>();
        assert_eq!(new_events.len(), usize::from(committed.is_some()));
        if let Some(committed) = committed { assert_eq!(new_events[0].event_seq, committed.event_ledger_seq); }
        let before_ledger = baseline.ordered_ledger.iter().map(|entry| (
            entry.event_id.as_str(), entry.event_seq, entry.event_stream_version, entry.transaction_seq,
            entry.aggregate_id.as_str(), entry.run_id.as_str(), entry.session_run_id.as_str(),
            entry.kernel_task_run_id.as_str(), entry.payload_hash.as_str(), entry.event_payload_json.as_str(),
        )).collect::<Vec<_>>();
        let after_ledger = observed.ordered_ledger.iter().filter(|entry| Some(entry.event_id.as_str()) != expected_event)
            .map(|entry| (
                entry.event_id.as_str(), entry.event_seq, entry.event_stream_version, entry.transaction_seq,
                entry.aggregate_id.as_str(), entry.run_id.as_str(), entry.session_run_id.as_str(),
                entry.kernel_task_run_id.as_str(), entry.payload_hash.as_str(), entry.event_payload_json.as_str(),
            )).collect::<Vec<_>>();
        assert_eq!(after_ledger, before_ledger, "complete ordered canonical ledger changed outside original Create");
    }

    async fn reconcile_producer_run(&mut self) -> TestResult {
        if self.producer_run.is_none() { return Ok(()); }
        self.await_producer_run().await?;
        let recovery = self.producer_run.as_ref().unwrap();
        let store = self.producer_store(&recovery.capture, 1)?;
        let observed = self.bootstrap.surreal.replay_producer_source_run(
            &recovery.capture, 1, &store, &recovery.expected,
        ).await?;
        self.producer_run.as_mut().unwrap().canonical = Some(observed);
        let recovery = self.producer_run.as_ref().unwrap();
        let completion = recovery.outcome.as_ref()
            .ok_or("original producer outcome is unknown; retain complete fixture")?;
        let committed = match &completion.result {
            Ok(committed) => Some(committed),
            Err(failure) => {
                if failure.original_operation_id != recovery.capture.operation_id {
                    return Err("producer outcome differs from original operation; retain complete fixture".into());
                }
                None
            }
        };
        Self::compare_producer_canonical_set(recovery, recovery.canonical.as_ref().unwrap(), committed);
        let recovery = self.producer_run.as_mut().unwrap();
        let completion = recovery.outcome.as_mut().unwrap();
        // This consumes only the matching original transaction finalization
        // proof. Callback origin, cancel success, or absence cannot substitute.
        if !recovery.transaction_acknowledged {
            if !self.bootstrap.surreal.acknowledge_producer_run_completion(&recovery.capture, completion)? {
                return Err("original producer finalization is unproved; retain complete fixture".into());
            }
            // Record the actual consumed-proof step before any later phase.
            recovery.transaction_acknowledged = true;
        }
        if self.bootstrap.surreal.transaction_settlement_pending(recovery.capture.operation_id) {
            return Err("original producer Create remains unsettled after proof acknowledgment".into());
        }
        self.producer_run = None;
        Ok(())
    }

    fn assert_session_vault_absent(&self, session_id: &str) -> TestResult {
        let config = self.bootstrap.surreal.config();
        let identity = serde_json::to_vec(&(
            config.path().to_string_lossy(), config.namespace(), config.database(),
        ))?;
        let installation = hex::encode(Sha256::digest(identity));
        let vault = OsKeychainSecretsVault::new(format!("handshake-local-accounts-{installation}"));
        match vault.get(session_id) {
            Err(SecretsVaultError::NoSecretForLane(key)) if key == session_id => Ok(()),
            Ok(secret) => {
                drop(secret);
                Err("original session credential remains in OS vault; retain complete fixture".into())
            }
            Err(SecretsVaultError::KeychainBackend(_)) => {
                Err("OS keychain read failed; credential absence is unverified".into())
            }
            Err(_) => Err("original session credential absence is unverified".into()),
        }
    }

    async fn cleanup(&mut self) -> TestResult {
        if let Some(member_permit) = &self.member_permit {
            self.member_permit_failure = member_permit.cleanup(&self.bootstrap.surreal).await?;
            self.member_permit = None;
        }
        if let Some(latch) = &self.prepared_latch { latch.release(); }
        if let Some(settlement) = self.settlement.as_mut() {
            let result = settlement.await;
            self.settlement.take();
            if matches!(result, Ok(Ok(()))) { self.activation_unsettled = false; }
        }
        if let Some(revocation) = self.revocation.as_mut() {
            let result = revocation.await;
            self.revocation.take();
            if matches!(&result, Ok(Ok(()))) { self.revocation_uncertain = false; }
            result??;
        }
        if self.activation_unsettled {
            if let Some(operation) = self.original_operation {
                let canonical = self.canonical(operation).await?;
                if !canonical["result"].is_null() && !canonical["witness"].is_null()
                    && !self.bootstrap.surreal.transaction_settlement_pending(operation)
                {
                    self.activation_unsettled = false;
                }
            }
        }
        if self.activation_unsettled || self.runtime_start_uncertain || self.session_exchange_uncertain
            || self.revocation_uncertain || self.settlement.is_some() {
            return Err("original activation owner is unresolved; retain complete fixture".into());
        }
        if let Some(artifacts) = self.artifact_case.as_mut() {
            artifacts.reconcile(&self.bootstrap.surreal).await?;
        }
        self.reconcile_producer_run().await?;
        if self.session.is_some() {
            let sessions = self.extra_sessions.iter().cloned()
                .chain(std::iter::once((self.token().to_owned(),
                    field(self.session.as_ref().unwrap(), "session_id")?.to_owned())))
                .collect::<Vec<_>>();
            for (token, session_id) in sessions {
                if !self.logged_out_sessions.contains(&token) {
                    let (status, value) = self.http("POST", "/authority/logout", Some(&token), Value::Null).await?;
                    assert_eq!(status, StatusCode::OK, "{value}");
                    // Preserve successful logout before the independent OS read.
                    self.logged_out_sessions.push(token);
                }
                // Recheck even previously logged-out sessions on every retry.
                self.assert_session_vault_absent(&session_id)?;
            }
        }
        *self.mounted.write().await = None;
        if let Some(runtime) = &self.runtime {
            if !self.runtime_drained {
                let report = runtime.shutdown_and_drain(BOUND).await;
                assert!(report.reclaim_task_quiesced, "{report:?}");
                assert!(matches!(&report.ledger, LedgerDrainJoinOutcome::Flushed | LedgerDrainJoinOutcome::AlreadyDrained));
                assert!(report.lease_released, "{report:?}");
                assert!(report.lease_retained_reason.is_none(), "{report:?}");
                self.runtime_drained = true;
            }
            self.assert_zero_open_rows(runtime).await?;
        }
        self.runtime = None;
        self.prepared_latch = None;
        if self.binding_installed {
            match self.previous_binding.take() {
                Some(value) => std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", value),
                None => std::env::remove_var("HANDSHAKE_STAGE_BINDING_FILE"),
            }
            self.binding_installed = false;
        }
        if self.member_permit_failure.is_some() {
            match self.backend.take() {
                Some(backend) => backend.close_and_preserve().await
                    .map_err(|_| "row 8 preserved store shutdown is unverified")?,
                None => self.bootstrap.surreal.shutdown().await
                    .map_err(|_| "row 8 preserved store shutdown is unverified")?,
            }
            return Ok(());
        }
        let backend = self.backend.as_ref().unwrap();
        // The canonical helper owns only another reference to the SAME storage.
        // Preserve the complete original backend/frame even if close/removal fails.
        crate::storage::tests::shutdown_and_remove_test_store(
            self.bootstrap.surreal.clone(), backend.data_dir.clone(),
        ).await?;
        assert!(!backend.data_dir.try_exists()?, "original backend directory survived cleanup");
        Ok(())
    }
}

struct OriginalFixtureFrame {
    runtime: tokio::runtime::Runtime,
    fixture: Fixture,
    finalized: bool,
}

impl OriginalFixtureFrame {
    fn finalize(&mut self) {
        while !self.finalized {
            let cleanup = std::panic::catch_unwind(AssertUnwindSafe(|| {
                self.runtime.block_on(AssertUnwindSafe(self.fixture.cleanup()).catch_unwind())
            }));
            if matches!(&cleanup, Ok(Ok(Ok(())))) {
                self.finalized = true;
                break;
            }
            // Diagnostics must not unwind past the owner of unresolved state.
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                match &cleanup {
                    Ok(Ok(Err(error))) => eprintln!("original fixture remains pending: {error}"),
                    _ => eprintln!("original fixture remains pending after cleanup panic"),
                }
            }));
            std::thread::sleep(BOUND);
        }
    }
}

impl Drop for OriginalFixtureFrame {
    fn drop(&mut self) {
        // Any exit hands the SAME fixture and runtime to actual finalization;
        // unresolved state never falls through to field destructors.
        self.finalize();
    }
}

fn run_case(body: impl for<'a> FnOnce(&'a mut Fixture) -> Case<'a>) -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let fixture = runtime.block_on(Fixture::open())?;
    let mut owner = OriginalFixtureFrame { runtime, fixture, finalized: false };
    let result = owner.runtime.block_on(AssertUnwindSafe(async {
        owner.fixture.authenticate().await?;
        body(&mut owner.fixture).await
    }).catch_unwind());
    if owner.fixture.member_permit.is_some() && !matches!(&result, Ok(Ok(()))) {
        eprintln!("row 8 proof body failed; original fixture remains under owned teardown");
    }
    owner.finalize();
    let member_permit_failure = owner.fixture.member_permit_failure;
    if let Some(failure) = member_permit_failure {
        eprintln!("{failure}");
    }
    match result {
        Ok(result) => result.and_then(|()| member_permit_failure.map_or(Ok(()), |failure| Err(failure.into()))),
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn field<'a>(value: &'a Value, key: &str) -> TestResult<&'a str> {
    value[key].as_str().ok_or_else(|| format!("missing canonical {key}").into())
}

async fn http(router: &Router, channel: &str, method: &str, path: &str,
    token: Option<&str>, value: Value) -> TestResult<(StatusCode, Value)>
{
    let mut request = Request::builder().method(method).uri(path)
        .header("content-type", "application/json")
        .header(crate::api::stage::HSK_HEADER_CHANNEL_BINDING_TOKEN, channel);
    if let Some(token) = token { request = request.header("x-hsk-session-token", token); }
    let response = router.clone().oneshot(request.body(Body::from(serde_json::to_vec(&value)?))?).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

#[test]
fn producer_source_capture_orders_grants_and_guards_cover_the_callback() -> TestResult {
    run_case(|fixture| Box::pin(async move {
        let second = fixture.create_workspace().await?;
        fixture.check_producer_captures(&second).await?;
        let current = fixture.capture_producer_pair(Uuid::now_v7(), &second).await?;
        let expected = Fixture::producer_run_input(&current, &second);
        fixture.check_producer_callback_guards(&current, &expected, &second).await?;
        let store = fixture.producer_store(&current, 0)?;
        fixture.producer_run_baseline(&current, &store, &expected).await?;
        Ok(())
    }))
}

#[test]
fn producer_source_capture_keeps_ordered_real_grants_and_rejects_invalid_pairs() -> TestResult {
    run_case(|fixture| Box::pin(async move {
        let second = fixture.create_workspace().await?;
        fixture.check_producer_captures(&second).await?;
        let current = fixture.capture_producer_pair(Uuid::now_v7(), &second).await?;
        let expected = Fixture::producer_run_input(&current, &second);
        fixture.check_producer_callback_guards(&current, &expected, &second).await?;
        fixture.start_producer_run(Arc::clone(&current), expected.clone()).await?;
        drop(current);
        fixture.await_producer_run().await?;
        let completion = fixture.producer_run.as_ref().unwrap().outcome.as_ref()
            .ok_or("original producer Create outcome is unknown")?;
        let stored = match &completion.result {
            Ok(stored) => stored,
            Err(failure) => {
                let message = format!("original producer Create failed: {failure}");
                fixture.reconcile_producer_run().await?;
                return Err(message.into());
            }
        };
        assert_eq!(stored.inner, expected);
        assert!(!stored.event_ledger_event_id.is_empty());
        fixture.reconcile_producer_run().await?;

        let failed_operation = Uuid::now_v7();
        let failed_capture = fixture.capture_producer_pair(failed_operation, &second).await?;
        let mut invalid = expected;
        invalid.run_id = failed_operation.to_string();
        invalid.idempotency_key = failed_operation.to_string();
        invalid.candidate_model_ids.clear();
        fixture.start_producer_run(Arc::clone(&failed_capture), invalid).await?;
        drop(failed_capture);
        fixture.await_producer_run().await?;
        let recovery = fixture.producer_run.as_ref().unwrap();
        let completion = recovery.outcome.as_ref().ok_or("missing original callback outcome")?;
        let failure = completion.result.as_ref()
            .expect_err("empty model candidates must fail inside the genuine Create callback");
        assert_eq!(failure.original_operation_id, recovery.capture.operation_id);
        assert!(matches!(
            &failure.origin,
            ProducerRunFailureOrigin::OriginalCallback(
                crate::swarm_orchestration::model_lane::ModelLaneError::InvalidInput(message),
            ) if message == "candidate_model_ids must contain at least one model id"
        ));
        fixture.reconcile_producer_run().await?;
        assert!(fixture.producer_run.is_none(),
            "proved original rollback retained its transaction obligation");
        Ok(())
    }))
}

#[test]
fn producer_source_capture_serializes_revocation_without_widening_other_grants() -> TestResult {
    run_case(|fixture| Box::pin(async move {
        let second = fixture.create_workspace().await?;
        let first_request = fixture.request(fixture.workspace.as_ref().unwrap(), "fs.read", ResourceAction::Read);
        let other_request = fixture.request(&second, "fs.read", ResourceAction::Read);
        let captured = fixture.bootstrap.surreal.capture_producer_source_facts(
            Uuid::now_v7(), &fixture.bootstrap.capability_registry, fixture.credentials(), vec![first_request.clone()],
        ).await?;
        let grant = captured.sources[0].decision.grant_id.clone();
        let storage = fixture.bootstrap.surreal.clone();
        fixture.revocation_uncertain = true;
        fixture.revocation = Some(tokio::spawn(async move {
            storage.revoke_grant(&grant).await
        }));
        tokio::time::timeout(BOUND, async {
            loop {
                assert!(!fixture.revocation.as_ref().unwrap().is_finished(), "revocation escaped held capture");
                // Tokio's fair RwLock blocks new readers behind a queued writer.
                // The capture still owns its read guard, so this cannot be an acquired writer.
                if fixture.bootstrap.surreal.inner.authority_publication_gate.try_read().is_err() { break; }
                tokio::task::yield_now().await;
            }
        }).await?;
        fixture.bootstrap.surreal.revalidate_producer_source_facts(&captured).await?;
        drop(captured);
        let completed = tokio::time::timeout(BOUND, fixture.revocation.as_mut().unwrap()).await?;
        fixture.revocation.take();
        completed??;
        fixture.revocation_uncertain = false;
        assert!(fixture.bootstrap.surreal.capture_producer_source_facts(
            Uuid::now_v7(), &fixture.bootstrap.capability_registry, fixture.credentials(), vec![first_request],
        ).await.is_err());
        let unrelated = fixture.bootstrap.surreal.capture_producer_source_facts(
            Uuid::now_v7(), &fixture.bootstrap.capability_registry, fixture.credentials(), vec![other_request],
        ).await?;
        fixture.bootstrap.surreal.revalidate_producer_source_facts(&unrelated).await?;
        drop(unrelated);
        Ok(())
    }))
}

#[test]
fn producer_source_capture_revalidates_real_grant_expiry_without_mutating_held_authority() -> TestResult {
    run_case(|fixture| Box::pin(async move {
        let session = fixture.bootstrap.surreal.authenticate_local_session(fixture.token(), &fixture.channel_hash()).await?;
        let external = Uuid::now_v7().to_string();
        let resource = fixture.bootstrap.surreal.register_workspace_resource(&session.identity, &external).await?;
        fixture.bootstrap.surreal.grant_resource(
            &session.identity.account_id, &session.identity.access_space_id,
            ResourceGrantSpec {
                principal_id: session.identity.principal_id.clone(), resource_id: resource.resource_id,
                actions: vec![ResourceAction::Read], capability_ids: vec!["fs.read".into()],
                expires_at: Some(Utc::now() + chrono::Duration::seconds(30)),
                delegation_chain: session.delegation_chain.clone(),
            },
        ).await?;
        let captured = fixture.bootstrap.surreal.capture_producer_source_facts(
            Uuid::now_v7(), &fixture.bootstrap.capability_registry, fixture.credentials(),
            vec![fixture.request(&external, "fs.read", ResourceAction::Read)],
        ).await?;
        let expiry = captured.sources[0].authority.grant_expires_at.clone().ok_or("actual grant expiry missing")?.into_inner();
        let remaining = (expiry - Utc::now()).to_std().unwrap_or_default();
        tokio::time::sleep(remaining + Duration::from_millis(100)).await;
        assert!(fixture.bootstrap.surreal.revalidate_producer_source_facts(&captured).await.is_err());
        drop(captured);
        Ok(())
    }))
}

#[test]
fn workspace_activation_observation_http_preserves_original_uuid_prepared_unknown_applied_and_scope_nonmutation() -> TestResult {
    run_case(|fixture| Box::pin(async move {
        let operation = Uuid::now_v7();
        fixture.original_operation = Some(operation);
        assert_eq!(fixture.observe(operation).await?.0, StatusCode::SERVICE_UNAVAILABLE,
            "genuine missing lifecycle authorization must fail closed");
        let latch = fixture.bootstrap.surreal.install_activation_prepared_test_latch(operation, BOUND)?;
        fixture.prepared_latch = Some(latch.clone());
        let router = fixture.router.clone();
        let channel = fixture.channel.clone();
        let token = fixture.token().to_owned();
        let workspace = fixture.workspace.clone().unwrap();
        let mut post = Box::pin(http(&router, &channel, "POST", "/authority/session", Some(&token),
            json!({"workspace_id": workspace, "operation_id": operation})));
        let request = tokio::select! {
            result = &mut post => panic!("activation returned before real request dispatch: {result:?}"),
            request = fixture.activation.recv() => request.ok_or("activation receiver closed")?,
        };
        assert_eq!(request.operation_id(), operation);
        let before = fixture.observe(operation).await?;
        assert_eq!(before.0, StatusCode::OK);
        let initial: handshake_account_activation::WorkspaceActivationObservation<Value> = serde_json::from_value(before.1.clone())?;
        assert!(matches!(initial.outcome, handshake_account_activation::WorkspaceActivationOutcome::Unresolved));
        assert!(matches!(initial.readiness, handshake_account_activation::WorkspaceActivationReadiness::Unavailable));
        assert_eq!(initial.operation_id, operation);
        assert_eq!(initial.authenticated_session_id, field(fixture.session.as_ref().unwrap(), "session_id")?);
        assert_eq!(initial.owner_account_id, field(fixture.session.as_ref().unwrap(), "account_id")?);
        assert_eq!(initial.actor_principal_id, field(fixture.session.as_ref().unwrap(), "principal_id")?);
        assert_eq!(initial.access_space_id, field(fixture.session.as_ref().unwrap(), "access_space_id")?);
        assert_eq!(initial.workspace_id, fixture.workspace.as_ref().unwrap().as_str());
        assert_eq!(fixture.canonical(operation).await?, Value::Null);
        request.authorize_for_publication().await.map_err(|error| format!("publication authorization: {error:?}"))?;
        fixture.start_runtime(&request).await?;
        let runtime = fixture.runtime.as_ref().unwrap().clone();
        let descriptor = runtime.runtime_instance().clone();
        let actual_descriptor = serde_json::to_value(&descriptor)?;
        let exact = request.scope().exact().clone();
        let mounted = fixture.mounted.clone();
        let bootstrap = fixture.bootstrap.clone();
        let actual_router = fixture.router.clone();
        fixture.activation_unsettled = true;
        fixture.settlement = Some(tokio::spawn(async move {
            request.acknowledge_with(&descriptor, || {
                let mut slot = mounted.try_write().map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({"error":"mount_busy"}))))?;
                *slot = Some(MountedApi::new(actual_router, runtime, bootstrap, exact));
                Ok(())
            }).await
        }));
        tokio::select! {
            result = &mut post => panic!("activation ACK escaped committed Prepared latch: {result:?}"),
            result = latch.wait_prepared() => result?,
        }
        let prepared_first = fixture.observe(operation).await?;
        let prepared_second = fixture.observe(operation).await?;
        assert_eq!(prepared_first.0, StatusCode::OK);
        assert_eq!(prepared_first, prepared_second, "GET must not mutate canonical Prepared");
        let prepared: handshake_account_activation::WorkspaceActivationObservation<Value> = serde_json::from_value(prepared_first.1.clone())?;
        assert_eq!(prepared.operation_id, operation);
        assert!(matches!(prepared.outcome, handshake_account_activation::WorkspaceActivationOutcome::Unresolved));
        assert!(matches!(prepared.readiness, handshake_account_activation::WorkspaceActivationReadiness::Unavailable));
        let original_prepared = fixture.canonical(operation).await?;
        assert_eq!(original_prepared["envelope"]["operation_id"], operation.to_string());
        assert_eq!(original_prepared["result"], Value::Null);
        assert_eq!(original_prepared["witness"], Value::Null);
        assert_eq!(original_prepared, fixture.canonical(operation).await?);
        // Lose the HTTP ACK while the actual committed Prepared owner remains held.
        drop(post);
        assert_eq!(prepared_first, fixture.observe(operation).await?);
        latch.release();
        let completed = tokio::time::timeout(BOUND, fixture.settlement.as_mut().unwrap()).await?;
        fixture.settlement.take();
        completed?.map_err(|error| format!("activation settlement uncertain: {error:?}"))?;
        fixture.activation_unsettled = false;
        let applied = fixture.observe(operation).await?;
        assert_eq!(applied.0, StatusCode::OK);
        let observed: handshake_account_activation::WorkspaceActivationObservation<Value> = serde_json::from_value(applied.1.clone())?;
        let handshake_account_activation::WorkspaceActivationOutcome::Applied { result, publication_witness } = observed.outcome
            else { return Err("real protected publication did not produce canonical Applied".into()); };
        let handshake_account_activation::WorkspaceActivationReadiness::Current { descriptor } = observed.readiness
            else { return Err("real protected Mounted publication is unavailable".into()); };
        assert_eq!(descriptor, actual_descriptor);
        assert_eq!(result.operation_id, operation);
        assert_eq!(result.owner_account_id, initial.owner_account_id);
        assert_eq!(result.actor_principal_id, initial.actor_principal_id);
        assert_eq!(result.authenticated_session_id, initial.authenticated_session_id);
        assert_eq!(result.access_space_id, initial.access_space_id);
        assert_eq!(result.workspace_id, initial.workspace_id);
        assert_eq!(publication_witness.operation_id, operation);
        assert_eq!(publication_witness.actual_runtime, actual_descriptor);
        assert_eq!(serde_json::to_value(&publication_witness.original_envelope)?, original_prepared["envelope"]);
        let canonical_applied = fixture.canonical(operation).await?;
        assert_eq!(canonical_applied["envelope"], original_prepared["envelope"]);
        assert_eq!(canonical_applied["witness"], applied.1["outcome"]["publication_witness"]);
        assert_eq!(canonical_applied["result"]["operation_id"], operation.to_string());
        let expected = handshake_account_activation::WorkspaceActivationExpected {
            operation_id: operation, owner_account_id: &initial.owner_account_id,
            actor_principal_id: &initial.actor_principal_id, authenticated_session_id: &initial.authenticated_session_id,
            access_space_id: &initial.access_space_id, workspace_id: &initial.workspace_id,
        };
        handshake_account_activation::parse_workspace_activation_ack(canonical_applied["result"].clone(), &expected)
            .map_err(|error| format!("canonical ACK: {error:?}"))?;
        assert_eq!(applied, fixture.observe(operation).await?, "GET Applied remains nonmutating");
        let other_workspace = fixture.create_workspace().await?;
        let wrong_scope = fixture.http("GET", &format!("/authority/workspaces/{other_workspace}/activation/{operation}"),
            Some(fixture.token()), Value::Null).await?;
        assert_eq!(wrong_scope.0, StatusCode::NOT_FOUND);
        let other_session = fixture.another_durable_session().await?;
        let foreign_session = fixture.http("GET", &format!("/authority/workspaces/{workspace}/activation/{operation}"),
            Some(&other_session), Value::Null).await?;
        assert_eq!(foreign_session.0, StatusCode::NOT_FOUND, "valid other durable session cannot read original outcome");
        let invalid = fixture.http("GET", &format!("/authority/workspaces/{workspace}/activation/{operation}"),
            Some("invalid-session-token"), Value::Null).await?;
        assert!(matches!(invalid.0, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN));
        assert_eq!(applied, fixture.observe(operation).await?);
        assert_eq!(canonical_applied, fixture.canonical(operation).await?);
        // Close only the drained runtime before reopening the SAME durable store/session.
        *fixture.mounted.write().await = None;
        let report = fixture.runtime.as_ref().unwrap().shutdown_and_drain(BOUND).await;
        assert!(report.reclaim_task_quiesced && report.lease_released, "{report:?}");
        assert!(matches!(&report.ledger, LedgerDrainJoinOutcome::Flushed | LedgerDrainJoinOutcome::AlreadyDrained));
        fixture.runtime_drained = true;
        fixture.assert_zero_open_rows(fixture.runtime.as_ref().unwrap()).await?;
        fixture.runtime = None;
        let reopened = fixture.backend.as_ref().unwrap().reopen_storage().await?;
        fixture.bootstrap.surreal = reopened;
        let (tx, receiver) = mpsc::channel(4);
        fixture.activation = receiver;
        fixture.router = crate::api::authority::bootstrap_routes(fixture.bootstrap.clone(), tx)
            .merge(crate::api::workspaces::bootstrap_routes(fixture.bootstrap.clone()))
            .layer(axum::Extension(fixture.mounted.clone()));
        assert_eq!(fixture.observe(operation).await?.0, StatusCode::SERVICE_UNAVAILABLE);
        // Reacquire authorization only through the genuine existing POST, after canonical
        // Applied was independently observed before close; preserve the SAME original UUID.
        let router = fixture.router.clone();
        let mut replay = Box::pin(http(&router, &channel, "POST", "/authority/session", Some(&token),
            json!({"workspace_id": workspace, "operation_id": operation})));
        let request = tokio::select! {
            result = &mut replay => panic!("reopen returned before genuine activation dispatch: {result:?}"),
            request = fixture.activation.recv() => request.ok_or("reopened activation receiver closed")?,
        };
        assert_eq!(request.operation_id(), operation);
        fixture.start_runtime(&request).await?;
        let runtime = fixture.runtime.as_ref().unwrap().clone();
        let descriptor = runtime.runtime_instance().clone();
        let mounted = fixture.mounted.clone();
        let bootstrap = fixture.bootstrap.clone();
        let actual_router = fixture.router.clone();
        let exact = request.scope().exact().clone();
        fixture.activation_unsettled = true;
        fixture.settlement = Some(tokio::spawn(async move {
            request.acknowledge_with(&descriptor, || {
                let mut slot = mounted.try_write().map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({"error":"mount_busy"}))))?;
                *slot = Some(MountedApi::new(actual_router, runtime, bootstrap, exact));
                Ok(())
            }).await
        }));
        let completed = tokio::time::timeout(BOUND, fixture.settlement.as_mut().unwrap()).await?;
        fixture.settlement.take();
        completed?.map_err(|error| format!("reopen Applied reconciliation: {error:?}"))?;
        fixture.activation_unsettled = false;
        let replay = tokio::time::timeout(BOUND, replay).await??;
        assert_eq!(replay.0, StatusCode::OK);
        handshake_account_activation::parse_workspace_activation_ack(replay.1, &expected)
            .map_err(|error| format!("reopened original ACK: {error:?}"))?;
        let reopened = fixture.observe(operation).await?;
        assert_eq!(reopened.0, StatusCode::OK);
        let reopened: handshake_account_activation::WorkspaceActivationObservation<Value> = serde_json::from_value(reopened.1)?;
        assert_eq!(reopened.operation_id, operation);
        assert!(matches!(reopened.readiness, handshake_account_activation::WorkspaceActivationReadiness::Unavailable));
        let handshake_account_activation::WorkspaceActivationOutcome::Applied { publication_witness: historical, .. } = reopened.outcome
            else { return Err("canonical Applied was lost on same-session reopen".into()); };
        assert_eq!(historical.operation_id, publication_witness.operation_id);
        assert_eq!(historical.original_envelope, publication_witness.original_envelope);
        assert_eq!(historical.actual_runtime, publication_witness.actual_runtime);
        assert_eq!(canonical_applied, fixture.canonical(operation).await?, "entire canonical envelope/result/witness survives reopen");
        Ok(())
    }))
}

#[test]
fn member_redemption_permit_preserves_four_nested_objects() -> TestResult {
    run_case(|fixture| Box::pin(async move {
        fixture.member_permit = Some(MemberPermitCase::new());
        let storage = fixture.bootstrap.surreal.clone();
        let registry = fixture.bootstrap.capability_registry.clone();
        let workspace = fixture.workspace.as_ref().unwrap().clone();
        let (administrator_resource, issuer) = fixture.member_enrollment_issuer(&workspace).await?;
        let case = fixture.member_permit.as_mut().unwrap();
        case.recipient_vault = Some(TestMemberRecipientVaultCustody::new(&storage));
        let credential = case.recipient_vault.as_mut().unwrap().provision()
            .await.map_err(|_| "row 8 recipient credential provisioning failed")?;

        let operation = Uuid::now_v7();
        let seed = MemberInvitationIssueSeed::new(&storage, MemberInvitationIssueSelectors {
            operation_id: operation,
            account_name: "isolated row 8 enrollment recipient".into(),
            workspace_id: workspace,
            administrator_resource,
        }, issuer.clone()).map_err(|_| "row 8 issue seed failed")?;
        let captured = storage.capture_member_invitation_submission(seed, registry.clone())
            .await.map_err(|_| "row 8 authenticated invitation capture failed")?;
        let original = captured.original().clone();
        let deadline = original.original_deadline;
        let vault = OwnedTestInvitation {
            vault: OsKeychainSecretsVault::new(original.intent.vault_namespace.clone()),
            reference: original.intent.vault_reference.clone(),
        };
        vault.require_absent()?;
        case.invitation_vault = Some(vault);
        let ticket = storage.admit_original_member_invitation(
            &case.invitations, registry.clone(), issuer.clone(), original, PRODUCER_OWNER_PASSWORD.into(),
        ).await.map_err(|_| "row 8 authenticated invitation admission failed")?;
        case.ticket = Some(ticket);
        let drained = case.ticket.as_ref().unwrap().drain().await;
        let CustodyObservation::Completed(completed) = drained.observation else {
            return Err("row 8 original invitation completion is unverified".into());
        };
        assert!(completed.descriptor().operation_id() == operation && completed.worker_finished_at() <= deadline,
            "row 8 original invitation completion differs");

        case.delivery = Some(MemberInvitationDeliveryFrame::start(&storage, registry, issuer, operation, deadline)
            .map_err(|_| "row 8 invitation delivery admission failed")?);
        let delivery = case.delivery.as_ref().unwrap().deliver().await
            .map_err(|_| "row 8 original invitation delivery failed")?;
        assert!(delivery.descriptor() == completed.descriptor(), "row 8 delivered descriptor differs");
        let attempt = Uuid::now_v7();
        let prepared = storage.prepare_member_recipient_redemption(
            credential, attempt, delivery.descriptor().clone(),
            zeroize::Zeroizing::new(delivery.recipient_token().to_owned()),
            format!("isolated-member-{}", Uuid::now_v7()), deadline.into_std(),
        ).await.map_err(|error| format!("row 8 genuine recipient preparation failed: {}", error_category(&error)))?;
        drop(delivery);
        let original = prepared.original.enrollment.clone();
        let permit = RecordId::new("member_enrollment_redemption_permits", attempt.to_string());
        assert!(read_member_permits(&storage, original.clone(), permit.clone()).await?.is_empty(),
            "row 8 permit existed before the authenticated installer");

        let installation = case.installation.clone();
        let worker_storage = storage.clone();
        let binding = storage.with_lease(move |client| Box::pin(async move {
            let result = async {
                let recipient = (*client).clone();
                let installer = (*client).clone();
                let identity = worker_storage.member_recipient_signin(
                    &recipient, &prepared.credential, &prepared.original.enrollment,
                    "member_enrollment_recipient",
                ).await?;
                let binding = prepared.permit_binding(&identity)?;
                *installation.lock().unwrap_or_else(|error| error.into_inner()) = Some(MemberPermitSubmission {
                    binding: binding.clone(),
                    outcome: MemberPermitInstallerOutcome::AwaitingReturn,
                });
                let outcome = worker_storage.install_member_recipient_permit(&installer, &prepared, &binding).await;
                installation.lock().unwrap_or_else(|error| error.into_inner()).as_mut().unwrap().outcome =
                    if outcome.is_ok() {
                        MemberPermitInstallerOutcome::Acknowledged
                    } else {
                        MemberPermitInstallerOutcome::ReturnedError
                    };
                outcome.map(|()| binding)
            }.await;
            Ok(result)
        })).await.map_err(|error| format!("row 8 original installer lease failed: {}", error_category(&error)))?
            .map_err(|error| format!("row 8 authenticated permit installation failed: {}", error_category(&error)))?;
        let rows = read_member_permits(&storage, original.clone(), permit).await?;
        let [row] = rows.as_slice() else {
            return Err("row 8 durable permit was not unique".into());
        };
        let row: MemberPermitReadback = member_recipient_decode(row.clone())
            .map_err(|_| "row 8 prepared permit did not have its typed fields")?;
        assert!(row.matches_identity(&binding) && row.attempt == attempt.to_string()
            && row.a_auth == original, "row 8 durable permit identity differs");
        assert!(row.original == binding.original, "row 8 original nested enrollment differs");
        assert!(row.account_before == binding.account_before, "row 8 nested account differs");
        assert!(row.principal_before == binding.principal_before, "row 8 nested principal differs");
        assert!(row.space_before == binding.space_before, "row 8 nested access space differs");
        case.installation.lock().unwrap_or_else(|error| error.into_inner()).take();
        Ok(())
    }))
}

/// The isolated store of the fixture refuses these writes with an engine error, inside the transaction of the writer.
async fn refuse_enrollment_writes(storage: &SurrealStorage, condition: &str) -> TestResult {
    storage.test_admin_query(format!(
        "DEFINE EVENT mt172_refused_write ON TABLE member_enrollments WHEN {condition} THEN {{ THROW 'HSK-TEST-REFUSED'; }};"
    )).await.map_err(|error| format!("the refusing event is not defined: {error}"))?.check()?;
    Ok(())
}

/// The refusal has to come from `refuse_enrollment_writes`, not from an invitation that ran out in the meantime.
fn require_test_refusal(refusal: &surrealdb::Error, deadline: tokio::time::Instant) -> TestResult {
    let category = error_category(refusal);
    if category.ends_with("schema_code=HSK-TEST-REFUSED") { return Ok(()); }
    let cause = if tokio::time::Instant::now() >= deadline {
        "the invitation of 60 seconds ran out, the machine was too slow"
    } else {
        "not the refusal of this test"
    };
    Err(format!("{cause}: {category}").into())
}

/// One issue is refused after its capture because of a wrong password, the other one by the store inside the first
/// transaction of the account controller. Red at the state before 143a: neither drain accepted a refused issue.
#[test]
fn issues_refused_after_their_capture_do_not_block_the_shutdown() -> TestResult {
    run_case(|fixture| Box::pin(async move {
        let storage = fixture.bootstrap.surreal.clone();
        let workspace = fixture.workspace.as_ref().unwrap().clone();
        let (administrator_resource, issuer) = fixture.member_enrollment_issuer(&workspace).await?;
        refuse_enrollment_writes(&storage, "$event = 'CREATE'").await?;
        let lifecycle = Arc::new(InvitationLifecycle::new());
        let runtime = crate::api::authority::MemberEnrollmentHttpRuntime::new(
            storage.clone(), fixture.bootstrap.capability_registry.clone(), lifecycle.clone(),
        );
        let router = fixture.router.clone().layer(axum::Extension(runtime.clone()));
        let issue = |operation: Uuid, password: &str| json!({
            "request_id": operation, "account_name": "isolated refused enrollment recipient",
            "workspace_id": workspace.clone(), "administrator_resource": administrator_resource.clone(),
            "current_password": password,
        });

        let operation = Uuid::now_v7();
        let mut case = MemberPermitCase::new();
        // The teardown removes the secret if the store does not refuse after all.
        let vault = OwnedTestInvitation {
            vault: OsKeychainSecretsVault::new(storage.member_invitation_vault_namespace()
                .map_err(|_| "the invitation vault has no namespace")?),
            reference: format!("invitation/identity_enrollment/{}", operation.hyphenated()),
        };
        vault.require_absent()?;
        case.invitation_vault = Some(vault);
        fixture.member_permit = Some(case);
        let wrong_password = http(&router, &fixture.channel, "POST", "/authority/member-enrollments",
            Some(&issuer.session_token), issue(Uuid::now_v7(), "not the password of the owner")).await;
        let refused = http(&router, &fixture.channel, "POST", "/authority/member-enrollments",
            Some(&issuer.session_token), issue(operation, PRODUCER_OWNER_PASSWORD)).await;
        let inventory = runtime.begin_shutdown();
        let ticket = match inventory.issues.last() {
            Some(issue) => issue.worker.wait().await.as_ref().as_ref().ok().cloned(),
            None => None,
        };
        fixture.member_permit.as_mut().unwrap().ticket = ticket.clone();
        assert_eq!((wrong_password?.0, refused?.0), (StatusCode::FORBIDDEN, StatusCode::FORBIDDEN));
        assert_eq!(inventory.issues.len(), 2);
        assert_eq!(inventory.issues_refused_after_capture().await, 1, "the wrong password is refused after the capture");
        let ticket = ticket.ok_or("the other issue did not reach its writer")?;
        let refusal = ticket.inspect_writer_failure(writer_failure_category).ok_or("the writer was not started")?;
        assert_eq!(refusal, "writer_stop=unknown account_step=1 account_error=storage schema_code=HSK-TEST-REFUSED");
        assert!(inventory.drain().await.complete, "refused issues are settled");
        assert!(lifecycle.drain().await, "a refusal inside the transaction of the account is settled");
        Ok(())
    }))
}

/// Red at the state before 143b for the redemption, and before 143a for the revocation. The proof that a settled
/// redemption releases its client is the assertion on `canonical_client()`. The invitation lives 60 seconds, so a very
/// slow machine can let it run out; the store then answers HSK-INVITATION-DENIED, and the failure text shows it.
#[test]
fn a_redemption_and_a_revocation_that_were_rolled_back_do_not_block_the_shutdown() -> TestResult {
    #[derive(surrealdb::types::SurrealValue)]
    struct Status { status: String }

    run_case(|fixture| Box::pin(async move {
        fixture.member_permit = Some(MemberPermitCase::new());
        let storage = fixture.bootstrap.surreal.clone();
        let registry = fixture.bootstrap.capability_registry.clone();
        let workspace = fixture.workspace.as_ref().unwrap().clone();
        let (administrator_resource, issuer) = fixture.member_enrollment_issuer(&workspace).await?;
        let case = fixture.member_permit.as_mut().unwrap();
        case.recipient_vault = Some(TestMemberRecipientVaultCustody::new(&storage));
        let credential = case.recipient_vault.as_mut().unwrap().provision()
            .await.map_err(|_| "recipient credential provisioning failed")?;

        let operation = Uuid::now_v7();
        let seed = MemberInvitationIssueSeed::new(&storage, MemberInvitationIssueSelectors {
            operation_id: operation, account_name: "isolated rolled back recipient".into(),
            workspace_id: workspace.clone(), administrator_resource: administrator_resource.clone(),
        }, issuer.clone()).map_err(|_| "issue seed failed")?;
        let original = storage.capture_member_invitation_submission(seed, registry.clone())
            .await.map_err(|_| "invitation capture failed")?.original().clone();
        let deadline = original.original_deadline;
        let vault = OwnedTestInvitation {
            vault: OsKeychainSecretsVault::new(original.intent.vault_namespace.clone()),
            reference: original.intent.vault_reference.clone(),
        };
        vault.require_absent()?;
        case.invitation_vault = Some(vault);
        case.ticket = Some(storage.admit_original_member_invitation(
            &case.invitations, registry.clone(), issuer.clone(), original, PRODUCER_OWNER_PASSWORD.into(),
        ).await.map_err(|_| "invitation admission failed")?);
        let CustodyObservation::Completed(_) = case.ticket.as_ref().unwrap().drain().await.observation else {
            return Err("the invitation was not completed".into());
        };
        case.delivery = Some(MemberInvitationDeliveryFrame::start(
            &storage, registry.clone(), issuer.clone(), operation, deadline,
        ).map_err(|_| "invitation delivery admission failed")?);
        let delivery = case.delivery.as_ref().unwrap().deliver().await.map_err(|_| "invitation delivery failed")?;

        refuse_enrollment_writes(&storage, "$event = 'UPDATE' AND $after.status IN ['consumed', 'revoked']").await?;
        let redemptions = Arc::new(MemberRecipientRedemptionRuntime::new(storage.clone(), credential)?);
        let request = redemptions.begin_operation(operation,
            zeroize::Zeroizing::new(delivery.recipient_token().to_owned()), format!("isolated-member-{}", Uuid::now_v7()),
        ).map_err(|_| "the redemption was not admitted")?;
        drop(delivery);
        let admitted = request.wait().await;
        let controller = admitted.as_ref().as_ref().map_err(|_| "the redemption was not prepared")?.clone();
        let outcome = controller.wait().await;
        let Err(MemberRecipientFailure::Rollback {
            original: ResourceAuthorityError::Storage(SurrealStorageError::Database(refusal)), cancel: None,
        }) = outcome.as_ref() else {
            return Err("the store did not refuse the redemption inside its transaction with a confirmed rollback".into());
        };
        require_test_refusal(refusal, deadline)?;
        assert!(controller.prepared.canonical_client().is_some(), "the refused redemption still holds its client");

        let original = RecordId::new("member_enrollments", operation.to_string());
        let permit = RecordId::new("member_enrollment_redemption_permits", request.attempt_id().to_string());
        let permits = read_member_permits(&storage, original.clone(), permit).await?;
        let [permit] = permits.as_slice() else { return Err("the permit is not unique".into()); };
        let permit: MemberPermitReadback = member_recipient_decode(permit.clone())?;
        assert_eq!(permit.state, "prepared", "the permit was written before the transaction and survives the rollback");

        let controllers = redemptions.begin_shutdown();
        assert!(matches!(controllers.as_slice(), [only] if Arc::ptr_eq(only, &controller)));
        assert!(controller.settle_for_shutdown(&outcome), "a confirmed rollback is settled");
        assert!(controller.prepared.canonical_client().is_none(), "a settled redemption drops its client");

        let revocations = Arc::new(MemberRevocationRuntime::new(storage.clone()));
        let seed = revocations.begin(registry, MemberRevocationServerInput {
            request_selector: Uuid::now_v7(), enrollment_operation_id: operation, workspace, administrator_resource,
            credentials: issuer, password: zeroize::Zeroizing::new(PRODUCER_OWNER_PASSWORD.to_owned()),
        }).map_err(|_| "the revocation was not admitted")?;
        let prepared = seed.wait().await;
        let effect = prepared.as_ref().as_ref().map_err(|_| "the revocation was not prepared")?.clone();
        let refused = effect.wait().await;
        let Err(failure @ MemberRevocationFailure::Authority(
            ResourceAuthorityError::Storage(SurrealStorageError::Database(refusal)),
        )) = refused.as_ref() else {
            return Err("the store did not refuse the revocation inside its transaction".into());
        };
        require_test_refusal(refusal, deadline)?;
        assert!(failure.settled_for_shutdown(), "a refusal inside the transaction is settled");

        let response = storage.test_admin_query_bound(
            "SELECT status FROM $original;".into(), MemberRecipientOriginalBinding { original },
        ).await?;
        let rows: Vec<Status> = super::super::decode_query_values(response, 0)?;
        assert!(matches!(rows.as_slice(), [row] if row.status == "active"), "both transactions left the invitation unchanged");
        Ok(())
    }))
}

/// Goes red if the drain accepts a redemption whose transaction is still held.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redemption_that_still_holds_its_transaction_blocks_the_shutdown() -> TestResult {
    let backend = embedded_test_backend().await?;
    let settled = backend.storage.with_lease(|client| Box::pin(async move {
        let transaction = Arc::new(client.clone().begin().await?);
        let failure = MemberRecipientFailure::RetainedTransaction(transaction.clone());
        let settled = [
            MemberRecipientPhase::NothingWritten, MemberRecipientPhase::PermitWritten,
            MemberRecipientPhase::TransactionUnproven, MemberRecipientPhase::Committed,
        ].map(|phase| failure.settled_for_shutdown(phase));
        drop(failure);
        if let Ok(transaction) = Arc::try_unwrap(transaction) { transaction.cancel().await?; }
        Ok(settled)
    })).await?;
    assert_eq!(settled, [false; 4]);
    backend.close_and_remove().await?;
    Ok(())
}

mod registry_extraction_tests;
