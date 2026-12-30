//! The published Studio client on one attached Vulkan client. Only the issuer
//! can unwrap a grant, and the original ledger decides every mutation.

mod convert;
mod operations;

use super::GpuClient;
use crate::{
    port as p, AuthorizationProvenance, AuthorizeRefusal, Claim, ClaimRequest, DeviceKey,
    DeviceLease, OperationId, OwnerDiagnostics, OwnerEvent, SettleRefusal, Subject,
};
use p::{ClientRefusal as Refusal, DenialCode as Denial, PortCounters};
use std::sync::{Arc, Mutex, MutexGuard};

/// An attached client with the published admission, lease and settlement contract.
pub struct PortClient {
    client: GpuClient,
    adapter: DeviceKey,
    issuer: p::GrantLedger,
    counts: Arc<Counts>,
}

/// The original claim, reachable only through its issuing client.
pub struct PortClaim {
    claim: Claim,
    counts: Arc<Counts>,
}

pub type PortGrant = p::GpuGrant<PortClaim>;

#[derive(Default)]
struct Counts(Mutex<PortCounters>);

impl Counts {
    fn lock(&self) -> MutexGuard<'_, PortCounters> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn bump(n: &mut u64) {
    *n = n.saturating_add(1);
}

impl Drop for PortClaim {
    fn drop(&mut self) {
        if self.claim.will_abandon() {
            bump(&mut self.counts.lock().abandoned);
        }
        // Claim::drop performs abandonment and any eligible reclamation.
    }
}

impl GpuClient {
    /// Transfer the attachment to the port. The host supplies an authorized
    /// attachment. Request provenance is opaque attribution, never a credential.
    pub fn into_port(self) -> PortClient {
        PortClient {
            adapter: self.identity().key,
            client: self,
            issuer: p::GrantLedger::default(),
            counts: Arc::default(),
        }
    }
}

impl PortClient {
    /// Process-local selector for the owner's complete adapter identity. Shared
    /// across attachments and same-adapter recovery, never a truncated UUID.
    pub fn device_id(&self) -> u64 {
        self.client.ledger.ledger_key()
    }

    fn bind(&self, claim: Claim, operation: p::GpuOperation) -> PortGrant {
        let info = claim.info();
        self.issuer.bind(
            PortClaim {
                claim,
                counts: Arc::clone(&self.counts),
            },
            p::GrantInfo {
                id: info.id.get(),
                generation: info.generation,
                policy_revision: info.policy_revision.0,
                budget_bytes: info.reserved_bytes,
                device_id: self.device_id(),
                backend: p::Backend::Vulkan,
                issuer: p::GrantIssuer::Host,
                operation,
                operation_id: info.operation_id.0,
                module: p::ModuleRef(info.module.0),
                client: p::ClientRef(info.client.0),
            },
        )
    }

    fn claim<'g>(&self, grant: &'g PortGrant) -> Result<&'g Claim, AuthorizeRefusal> {
        if let Some(payload) = self.issuer.claim(grant) {
            return Ok(&payload.claim);
        }
        bump(&mut self.counts.lock().stale_grant);
        self.client
            .owner
            .outbox
            .record(OwnerEvent::AuthorizeRefused {
                subject: Subject::client(self.client.module(), self.client.client()),
                reason: AuthorizeRefusal::Unknown.number(),
            });
        Err(AuthorizeRefusal::Unknown)
    }

    fn admission(
        &self,
        ask: &p::AdmissionRequest,
        canceled: &dyn Fn() -> bool,
    ) -> Result<Claim, Refusal> {
        let request = ClaimRequest {
            operation: ask.operation.into(),
            operation_id: OperationId(ask.operation_id),
            reserve_bytes: ask.requested_bytes,
            provenance: AuthorizationProvenance(ask.provenance),
        };
        let module = self.client.module();
        let client = self.client.client();
        let (reason, error) = if canceled() {
            (8, Refusal::Canceled)
        } else if ask.module.0 != module.0 || ask.client.0 != client.0 {
            (9, Refusal::Denied(Denial::AttributionMismatch))
        } else if matches!(ask.device, p::DeviceRef::Id(id) if id != self.device_id())
            || self.client.identity().key != self.adapter
        {
            (10, Refusal::Denied(Denial::DeviceMismatch))
        } else {
            return self.client.admit(&request).map_err(Into::into);
        };
        self.client
            .owner
            .outbox
            .record(OwnerEvent::AdmissionDenied {
                subject: Subject::request(module, client, &request),
                reason,
            });
        Err(error)
    }

    fn settle_inner(
        &self,
        grant: &PortGrant,
        residency: Option<p::ChargeClass>,
        mut settlement: p::Settlement,
    ) -> Result<p::SettleReceipt, p::SettleError> {
        let claim = self.claim(grant).map_err(|_| p::SettleError::StaleGrant)?;
        let result = match residency {
            Some(class) => {
                self.client
                    .ledger
                    .settle_residency(claim, class.into(), settlement.into())
            }
            None => self.client.settle(claim, settlement.into()),
        };
        let receipt = result.map_err(|reason| self.settle_error(reason))?;
        bump(&mut self.counts.lock().settled);
        settlement.retained = receipt.settlement.retained.into();
        Ok(p::SettleReceipt {
            grant: grant.info(),
            settlement,
            observed: receipt.observed.into(),
            disposition: receipt.disposition.into(),
            released_bytes: receipt.released_bytes,
        })
    }

    fn settle_error(&self, reason: SettleRefusal) -> p::SettleError {
        match reason {
            SettleRefusal::DoubleRelease => bump(&mut self.counts.lock().double_release),
            SettleRefusal::LateRelease => bump(&mut self.counts.lock().late_release),
            SettleRefusal::StaleClaim => bump(&mut self.counts.lock().stale_grant),
            _ => {}
        }
        reason.into()
    }
}

impl p::GpuClientPort for PortClient {
    type Claim = PortClaim;
    type Lease = DeviceLease;

    fn admit(
        &self,
        request: &p::AdmissionRequest,
        canceled: &dyn Fn() -> bool,
    ) -> Result<PortGrant, Refusal> {
        let result = self.admission(request, canceled);
        {
            let mut counts = self.counts.lock();
            match &result {
                Ok(_) => bump(&mut counts.admitted),
                Err(Refusal::Canceled) => bump(&mut counts.canceled),
                Err(Refusal::Denied(_)) => bump(&mut counts.denied),
                Err(Refusal::Lost { .. }) => bump(&mut counts.lost),
                Err(Refusal::Unavailable) => bump(&mut counts.unavailable),
            }
        }
        result.map(|claim| self.bind(claim, request.operation))
    }

    fn authorize(&self, grant: &PortGrant) -> Result<(), Refusal> {
        self.client
            .authorize(self.claim(grant)?)
            .map_err(Into::into)
    }

    fn lease(&self, grant: &PortGrant) -> Result<DeviceLease, Refusal> {
        self.client.lease(self.claim(grant)?).map_err(Into::into)
    }

    fn charge(
        &self,
        grant: &PortGrant,
        class: p::ChargeClass,
        bytes: u64,
    ) -> Result<(), p::ChargeRefusal> {
        let claim = self
            .claim(grant)
            .map_err(|reason| p::ChargeRefusal::NotAuthorized(reason.into()))?;
        self.client
            .charge(claim, class.into(), bytes)
            .map_err(Into::into)
    }

    fn discharge(
        &self,
        grant: &PortGrant,
        class: p::ChargeClass,
        bytes: u64,
    ) -> Result<(), p::ChargeRefusal> {
        let claim = self
            .claim(grant)
            .map_err(|reason| p::ChargeRefusal::NotAuthorized(reason.into()))?;
        self.client
            .discharge(claim, class.into(), bytes)
            .map_err(Into::into)
    }

    fn settle(
        &self,
        grant: &PortGrant,
        settlement: p::Settlement,
    ) -> Result<p::SettleReceipt, p::SettleError> {
        self.settle_inner(grant, None, settlement)
    }

    fn settle_residency(
        &self,
        grant: &PortGrant,
        class: p::ChargeClass,
        settlement: p::Settlement,
    ) -> Result<p::SettleReceipt, p::SettleError> {
        self.settle_inner(grant, Some(class), settlement)
    }

    fn release_retained(&self, grant: &PortGrant) -> Result<p::ReleaseReceipt, p::SettleError> {
        let claim = self.claim(grant).map_err(|_| p::SettleError::StaleGrant)?;
        let receipt = self
            .client
            .release_retained(claim)
            .map_err(|reason| self.settle_error(reason))?;
        bump(&mut self.counts.lock().retained_released);
        Ok(p::ReleaseReceipt {
            grant: grant.info(),
            released_bytes: receipt.released_bytes,
        })
    }

    fn rebind(
        &self,
        grant: &PortGrant,
        canceled: &dyn Fn() -> bool,
    ) -> Result<PortGrant, p::RebindRefusal> {
        let claim = self
            .claim(grant)
            .map_err(|_| p::RebindRefusal::StaleGrant)?;
        if canceled() {
            bump(&mut self.counts.lock().canceled);
            self.client
                .owner
                .outbox
                .record(OwnerEvent::ClaimRebindRefused {
                    subject: Subject::claim(&claim.info()),
                    reason: 11,
                });
            return Err(p::RebindRefusal::Canceled);
        }
        let successor = self.client.rebind_claim(claim)?;
        bump(&mut self.counts.lock().rebound);
        Ok(self.bind(successor, grant.info().operation))
    }

    fn counters(&self) -> PortCounters {
        let mut counts = *self.counts.lock();
        (counts.outstanding, counts.in_flight) = self.client.ledger.port_usage();
        counts
    }
}
