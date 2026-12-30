//! Settlement and the release of retained memory: each reservation ends exactly once, and only on evidence.

use super::client::{locate, Actor};
use super::{bump, Claim, ClaimState, LedgerClient, Located, Record, Shared, State, TOMB_CLOSED};
use crate::diag::{OwnerEvent, Subject};
use crate::outcome::SettleRefusal;
use crate::records::{
    ByteQuantity, ChargeClass, ClaimDisposition, ReleaseReceipt, SettleOutcome, SettleReceipt,
    Settlement, WorkObserved,
};
use std::sync::atomic::Ordering;

/// Whether `outcome` says something else than the owner observed of the work under `record`.
///
/// `Canceled`, `Failed` and `Abandoned` say how the client's operation ended, which the owner does not observe; the
/// receipt carries what it did observe.
fn contradicts(record: &Record, outcome: SettleOutcome) -> bool {
    let work = record.work;
    let total = record.prior.plus(work);
    match outcome {
        SettleOutcome::Completed => {
            // Memory work with no submission at all may complete: it took a lease or charged memory, and its
            // device is still there.
            let without_submission = total == WorkObserved::default()
                && record.touched
                && !record.device_lost
                && !record.rebound;
            work.lost > 0
                || (record.prior.lost > 0 && work.completed == 0)
                || (total.completed == 0 && !without_submission)
        }
        SettleOutcome::NoEffect => total.completed > 0 || total.lost > 0,
        SettleOutcome::Lost => total.lost == 0 && !record.device_lost && !record.rebound,
        SettleOutcome::Canceled | SettleOutcome::Failed | SettleOutcome::Abandoned => false,
    }
}

impl Claim {
    /// Settle the work of this claim: [`LedgerClient::settle`], also when the client's handle is gone.
    pub fn settle(&self, settlement: Settlement) -> Result<SettleReceipt, SettleRefusal> {
        self.ledger.settle(self, self.holder(), settlement, None)
    }

    /// Release the retained memory of this claim: [`LedgerClient::release_retained`], also when the client's handle
    /// is gone.
    pub fn release_retained(&self) -> Result<ReleaseReceipt, SettleRefusal> {
        self.ledger.release_retained(self, self.holder())
    }
}

impl LedgerClient {
    /// Settle the work of `claim` exactly once. Refused while anything is in flight, when the outcome contradicts
    /// what the owner observed, and as closing while a device lease is out.
    pub fn settle(
        &self,
        claim: &Claim,
        settlement: Settlement,
    ) -> Result<SettleReceipt, SettleRefusal> {
        self.shared
            .settle(claim, self.actor(claim), settlement, None)
    }

    /// Reconcile the client's last measured single-class residency only if this
    /// very generation was destroyed with exactly that charge still on it.
    pub fn settle_residency(
        &self,
        claim: &Claim,
        class: ChargeClass,
        settlement: Settlement,
    ) -> Result<SettleReceipt, SettleRefusal> {
        self.shared
            .settle(claim, self.actor(claim), settlement, Some(class))
    }

    /// Release the retained memory of a settled claim exactly once. Refused before settlement and while a
    /// device lease is out.
    pub fn release_retained(&self, claim: &Claim) -> Result<ReleaseReceipt, SettleRefusal> {
        self.shared.release_retained(claim, self.actor(claim))
    }
}

impl Shared {
    fn settle_locked(
        state: &mut State,
        claim: &Claim,
        actor: Actor,
        mut settlement: Settlement,
        residency: Option<ChargeClass>,
    ) -> Result<SettleReceipt, SettleRefusal> {
        match locate(state, claim, actor) {
            Located::Foreign => return Err(SettleRefusal::StaleClaim),
            Located::Closed => return Err(SettleRefusal::DoubleRelease),
            Located::Superseded => return Err(SettleRefusal::LateRelease),
            Located::Live => {}
        }
        let id = claim.info.id.0;
        let Some(record) = state.live.get(&id) else {
            return Err(SettleRefusal::StaleClaim);
        };
        if record.state == ClaimState::Retained {
            return Err(SettleRefusal::AlreadySettled);
        }
        if let (Some(class), ByteQuantity::Measured(bytes)) = (residency, settlement.retained) {
            if record.device_gone && record.retired_residency == Some((class, bytes)) {
                settlement.retained = ByteQuantity::Measured(0);
            }
        }
        // Even a retaining settlement must wait for the actual size or rollback.
        if record.placing > 0 {
            let placing = u32::try_from(record.placing).unwrap_or(u32::MAX);
            return Err(SettleRefusal::ResourcesOutstanding {
                resources: record.owned.saturating_add(placing),
            });
        }
        // The owner's own count wins over what the client reports: a submission the owner has not seen
        // finish keeps the claim unsettled (GUI-DESKTOP-033).
        let in_flight = record.in_flight.max(settlement.in_flight);
        if in_flight > 0 {
            return Err(SettleRefusal::InFlight { in_flight });
        }
        // So does its own observation: no receipt says something else than what happened on the device
        // (GPU-QUOTA-014).
        let observed = record.prior.plus(record.work);
        if contradicts(record, settlement.outcome) {
            return Err(SettleRefusal::OutcomeContradicted { observed });
        }
        // Closing says nothing is left on the device; objects made from a lease may be. A retaining
        // settlement keeps its leases until the retained memory is released.
        let leases = record.leases;
        if leases > 0 && settlement.retained == ByteQuantity::Measured(0) {
            return Err(SettleRefusal::LeaseOutstanding { leases });
        }
        // So do resources the owner made for the claim, until it destroyed them.
        if record.owned > 0 && settlement.retained == ByteQuantity::Measured(0) {
            return Err(SettleRefusal::ResourcesOutstanding {
                resources: record.owned,
            });
        }
        let info = record.info;
        let reserved_bytes = record.charged_bytes;
        let held_bytes = record.held_bytes();
        let keep_bytes = match settlement.retained {
            ByteQuantity::Measured(retained_bytes) if retained_bytes > reserved_bytes => {
                return Err(SettleRefusal::RetainedExceedsReservation {
                    reserved_bytes,
                    retained_bytes,
                })
            }
            // The claim's own charges say it still holds more than it reports here.
            ByteQuantity::Measured(retained_bytes) if retained_bytes < held_bytes => {
                return Err(SettleRefusal::RetainedBelowCharged {
                    charged_bytes: held_bytes,
                    retained_bytes,
                })
            }
            ByteQuantity::Measured(retained_bytes) => retained_bytes,
            // Not measured: the whole reservation stays charged. Unknown never becomes zero.
            ByteQuantity::Estimated(_) | ByteQuantity::Unknown => reserved_bytes,
        };
        let released_bytes = reserved_bytes.saturating_sub(keep_bytes);
        let disposition = if settlement.retained == ByteQuantity::Measured(0) {
            if let Some(record) = state.live.remove(&id) {
                record.tomb.store(TOMB_CLOSED, Ordering::Release);
            }
            ClaimDisposition::Closed
        } else {
            if let Some(record) = state.live.get_mut(&id) {
                record.state = ClaimState::Retained;
                record.charged_bytes = keep_bytes;
                record.committed_bytes = 0;
                record.staging_bytes = 0;
            }
            ClaimDisposition::Retained {
                charged_bytes: keep_bytes,
            }
        };
        state.charged_bytes = state.charged_bytes.saturating_sub(released_bytes);
        Ok(SettleReceipt {
            claim: info,
            settlement,
            observed,
            disposition,
            released_bytes,
        })
    }

    fn settle(
        &self,
        claim: &Claim,
        actor: Actor,
        settlement: Settlement,
        residency: Option<ChargeClass>,
    ) -> Result<SettleReceipt, SettleRefusal> {
        let result = {
            let mut guard = self.lock();
            let state = &mut *guard;
            let result = Self::settle_locked(state, claim, actor, settlement, residency);
            match &result {
                Ok(receipt) => {
                    bump(&mut state.counters.settled);
                    if matches!(receipt.disposition, ClaimDisposition::Retained { .. }) {
                        bump(&mut state.counters.settled_retaining);
                    }
                }
                Err(refusal) => count_refusal(state, *refusal),
            }
            result
        };
        let event = match &result {
            Ok(receipt) => OwnerEvent::Settled {
                subject: Subject::claim(&receipt.claim),
                outcome: receipt.settlement.outcome.number(),
                released_bytes: receipt.released_bytes,
                retained_bytes: match receipt.disposition {
                    ClaimDisposition::Closed => 0,
                    ClaimDisposition::Retained { charged_bytes } => charged_bytes,
                },
            },
            Err(refusal) => settle_refused(actor, *refusal),
        };
        self.emit(event);
        result
    }

    fn release_retained(
        &self,
        claim: &Claim,
        actor: Actor,
    ) -> Result<ReleaseReceipt, SettleRefusal> {
        let result = {
            let mut guard = self.lock();
            let state = &mut *guard;
            let result = Self::release_locked(state, claim, actor);
            match &result {
                Ok(_) => bump(&mut state.counters.retained_released),
                Err(refusal) => count_refusal(state, *refusal),
            }
            result
        };
        let event = match &result {
            Ok(receipt) => OwnerEvent::RetainedReleased {
                subject: Subject::claim(&receipt.claim),
                released_bytes: receipt.released_bytes,
            },
            Err(refusal) => settle_refused(actor, *refusal),
        };
        self.emit(event);
        result
    }

    fn release_locked(
        state: &mut State,
        claim: &Claim,
        actor: Actor,
    ) -> Result<ReleaseReceipt, SettleRefusal> {
        match locate(state, claim, actor) {
            Located::Foreign => return Err(SettleRefusal::StaleClaim),
            Located::Closed => return Err(SettleRefusal::DoubleRelease),
            Located::Superseded => return Err(SettleRefusal::LateRelease),
            Located::Live => {}
        }
        let id = claim.info.id.0;
        match state.live.get(&id) {
            None => return Err(SettleRefusal::StaleClaim),
            Some(record) if record.state == ClaimState::Open => {
                return Err(SettleRefusal::NotSettled)
            }
            Some(record) if record.leases > 0 => {
                return Err(SettleRefusal::LeaseOutstanding {
                    leases: record.leases,
                })
            }
            Some(record) if record.owned > 0 => {
                return Err(SettleRefusal::ResourcesOutstanding {
                    resources: record.owned,
                })
            }
            Some(_) => {}
        }
        let Some(record) = state.live.remove(&id) else {
            return Err(SettleRefusal::StaleClaim);
        };
        record.tomb.store(TOMB_CLOSED, Ordering::Release);
        state.charged_bytes = state.charged_bytes.saturating_sub(record.charged_bytes);
        Ok(ReleaseReceipt {
            claim: record.info,
            released_bytes: record.charged_bytes,
        })
    }
}

fn settle_refused(actor: Actor, refusal: SettleRefusal) -> OwnerEvent {
    OwnerEvent::SettleRefused {
        subject: actor.subject,
        reason: refusal.number(),
    }
}

fn count_refusal(state: &mut State, refusal: SettleRefusal) {
    bump(&mut state.counters.settle_refused);
    if refusal == SettleRefusal::DoubleRelease {
        bump(&mut state.counters.double_release);
    }
}
