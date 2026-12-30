//! Exhaustive translations at the published contract boundary.

use crate::{
    port as p, AdmissionDenial, AuthorizeRefusal, ByteQuantity, ChargeClass, ChargeRefusal,
    ClaimDisposition, OperationKind, RebindRefusal, SettleOutcome, SettleRefusal, Settlement,
    WorkObserved,
};
use p::{ClientRefusal as Refusal, DenialCode as Denial};

impl From<p::GpuOperation> for OperationKind {
    fn from(value: p::GpuOperation) -> Self {
        match value {
            p::GpuOperation::Render => Self::Render,
            p::GpuOperation::Compute => Self::Compute,
            p::GpuOperation::Upload => Self::Upload,
            p::GpuOperation::Readback => Self::Readback,
            p::GpuOperation::Display => Self::Display,
        }
    }
}

impl From<p::ChargeClass> for ChargeClass {
    fn from(value: p::ChargeClass) -> Self {
        match value {
            p::ChargeClass::Committed => Self::Committed,
            p::ChargeClass::Staging => Self::Staging,
        }
    }
}

impl From<p::ByteQuantity> for ByteQuantity {
    fn from(value: p::ByteQuantity) -> Self {
        match value {
            p::ByteQuantity::Measured(n) => Self::Measured(n),
            p::ByteQuantity::Estimated(n) => Self::Estimated(n),
            p::ByteQuantity::Unknown => Self::Unknown,
        }
    }
}

impl From<ByteQuantity> for p::ByteQuantity {
    fn from(value: ByteQuantity) -> Self {
        match value {
            ByteQuantity::Measured(n) => Self::Measured(n),
            ByteQuantity::Estimated(n) => Self::Estimated(n),
            ByteQuantity::Unknown => Self::Unknown,
        }
    }
}

impl From<p::Settlement> for Settlement {
    fn from(value: p::Settlement) -> Self {
        Self {
            in_flight: value.in_flight,
            retained: value.retained.into(),
            peak: value.peak.into(),
            evictions: value.evictions,
            native_driver: value.native_driver.into(),
            outcome: match value.outcome {
                p::SettleOutcome::Completed => SettleOutcome::Completed,
                p::SettleOutcome::Canceled => SettleOutcome::Canceled,
                p::SettleOutcome::Failed => SettleOutcome::Failed,
                p::SettleOutcome::Lost => SettleOutcome::Lost,
                p::SettleOutcome::NoEffect => SettleOutcome::NoEffect,
                p::SettleOutcome::Abandoned => SettleOutcome::Abandoned,
            },
        }
    }
}

impl From<WorkObserved> for p::WorkObserved {
    fn from(work: WorkObserved) -> Self {
        Self {
            completed: work.completed,
            lost: work.lost,
            no_effect: work.no_effect,
        }
    }
}

impl From<ClaimDisposition> for p::ClaimDisposition {
    fn from(value: ClaimDisposition) -> Self {
        match value {
            ClaimDisposition::Closed => Self::Closed,
            ClaimDisposition::Retained { charged_bytes } => Self::Retained { charged_bytes },
        }
    }
}

impl From<AdmissionDenial> for Refusal {
    fn from(reason: AdmissionDenial) -> Self {
        Self::Denied(match reason {
            AdmissionDenial::HostQuotaUnavailable => Denial::QuotaUnavailable,
            AdmissionDenial::BudgetExceeded { requested_bytes } => {
                Denial::BudgetExceeded { requested_bytes }
            }
            AdmissionDenial::ClaimLimit { max_claims } => Denial::ClaimLimit { max_claims },
            AdmissionDenial::DeviceLost { generation } => return Self::Lost { generation },
            AdmissionDenial::DeviceUnavailable => return Self::Unavailable,
            AdmissionDenial::AdmissionClosed => Denial::AdmissionClosed,
            AdmissionDenial::ClientDetached => Denial::ClientDetached,
        })
    }
}

impl From<AuthorizeRefusal> for Refusal {
    fn from(reason: AuthorizeRefusal) -> Self {
        Self::Denied(match reason {
            AuthorizeRefusal::Lost { generation } => return Self::Lost { generation },
            AuthorizeRefusal::DeviceUnavailable => return Self::Unavailable,
            AuthorizeRefusal::Revoked => Denial::Revoked,
            AuthorizeRefusal::Settled => Denial::Settled,
            AuthorizeRefusal::Unknown => Denial::StaleGrant,
            AuthorizeRefusal::InFlightLimit { max_in_flight } => {
                Denial::InFlightLimit { max_in_flight }
            }
            AuthorizeRefusal::Abandoned => Denial::Abandoned,
        })
    }
}

impl From<ChargeRefusal> for p::ChargeRefusal {
    fn from(reason: ChargeRefusal) -> Self {
        match reason {
            ChargeRefusal::NotAuthorized(why) => Self::NotAuthorized(why.into()),
            ChargeRefusal::ReservationExceeded {
                reserved_bytes,
                charged_bytes,
                requested_bytes,
            } => Self::ReservationExceeded {
                reserved_bytes,
                charged_bytes,
                requested_bytes,
            },
            ChargeRefusal::NotCharged {
                charged_bytes,
                requested_bytes,
            } => Self::NotCharged {
                charged_bytes,
                requested_bytes,
            },
        }
    }
}

impl From<SettleRefusal> for p::SettleError {
    fn from(reason: SettleRefusal) -> Self {
        match reason {
            SettleRefusal::DoubleRelease => Self::DoubleRelease,
            SettleRefusal::LateRelease => Self::LateRelease,
            SettleRefusal::StaleClaim => Self::StaleGrant,
            SettleRefusal::InFlight { in_flight } => Self::InFlight { in_flight },
            SettleRefusal::LeaseOutstanding { leases } => Self::LeaseOutstanding { leases },
            SettleRefusal::ResourcesOutstanding { resources } => {
                Self::ResourcesOutstanding { resources }
            }
            SettleRefusal::RetainedExceedsReservation {
                reserved_bytes,
                retained_bytes,
            } => Self::RetainedExceedsReservation {
                reserved_bytes,
                retained_bytes,
            },
            SettleRefusal::RetainedBelowCharged {
                charged_bytes,
                retained_bytes,
            } => Self::RetainedBelowCharged {
                charged_bytes,
                retained_bytes,
            },
            SettleRefusal::NotSettled => Self::NotSettled,
            SettleRefusal::AlreadySettled => Self::AlreadySettled,
            SettleRefusal::OutcomeContradicted { observed } => Self::OutcomeContradicted {
                observed: observed.into(),
            },
        }
    }
}

impl From<RebindRefusal> for p::RebindRefusal {
    fn from(reason: RebindRefusal) -> Self {
        match reason {
            RebindRefusal::NotLost => Self::NotLost,
            RebindRefusal::Lost { generation } => Self::Lost { generation },
            RebindRefusal::DeviceUnavailable => Self::DeviceUnavailable,
            RebindRefusal::DeviceChanged => Self::DeviceChanged,
            RebindRefusal::NotOpen => Self::NotOpen,
            RebindRefusal::InFlight { in_flight } => Self::InFlight { in_flight },
            RebindRefusal::LeaseOutstanding { leases } => Self::LeaseOutstanding { leases },
            RebindRefusal::MemoryHeld { bytes } => Self::MemoryHeld { bytes },
            RebindRefusal::ResourcesHeld { resources } => Self::ResourcesHeld { resources },
            RebindRefusal::Unknown => Self::StaleGrant,
        }
    }
}
