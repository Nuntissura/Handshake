//! Pure capture bookkeeping. Host-owned results, effects, authorization and cleanup remain external.
use std::sync::Arc;
use crate::claim::{
    validate_current, CanonicalId, ClaimDomain, ClaimError, ClaimSnapshot, Incarnation, MessageCursor,
    ReducedClaim, ReservationRecord,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureKind { Newline, FinalTail }

#[derive(PartialEq, Eq)]
pub struct CaptureCommand<I: Eq> {
    operation_id: CanonicalId,
    message_id: CanonicalId,
    idempotency_key: CanonicalId,
    original_owner: Incarnation,
    expected: ClaimSnapshot,
    payload_ref: CanonicalId,
    payload_sha256: [u8; 32],
    kind: CaptureKind,
    intent: I,
}

impl<I: Eq> CaptureCommand<I> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        operation_id: CanonicalId, message_id: CanonicalId, idempotency_key: CanonicalId,
        original_owner: Incarnation, expected: ClaimSnapshot, payload_ref: CanonicalId,
        payload_sha256: [u8; 32], kind: CaptureKind, intent: I,
    ) -> Result<Self, CaptureError> {
        if expected.head().incarnation() != &original_owner {
            return Err(CaptureError::CommandConflict);
        }
        Ok(Self { operation_id, message_id, idempotency_key, original_owner, expected,
            payload_ref, payload_sha256, kind, intent })
    }
    pub fn operation_id(&self) -> &CanonicalId { &self.operation_id }
    pub fn message_id(&self) -> &CanonicalId { &self.message_id }
    pub fn idempotency_key(&self) -> &CanonicalId { &self.idempotency_key }
    pub fn original_owner(&self) -> &Incarnation { &self.original_owner }
    pub fn expected(&self) -> &ClaimSnapshot { &self.expected }
    pub fn payload_ref(&self) -> &CanonicalId { &self.payload_ref }
    pub fn payload_sha256(&self) -> &[u8; 32] { &self.payload_sha256 }
    pub fn kind(&self) -> CaptureKind { self.kind }
    pub fn intent(&self) -> &I { &self.intent }
}

#[derive(Clone, PartialEq, Eq)]
pub struct CaptureTicket {
    operation_id: CanonicalId,
    reservation_id: CanonicalId,
    original_owner: Incarnation,
}
impl CaptureTicket {
    pub fn operation_id(&self) -> &CanonicalId { &self.operation_id }
    pub fn reservation_id(&self) -> &CanonicalId { &self.reservation_id }
    pub fn original_owner(&self) -> &Incarnation { &self.original_owner }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapturePhase { Prepared, WriteInstalled, Pending, Settled, Unknown, Adopted, Staged, FlightRecorded }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reconciliation { HistoricalData, AbsentUnstarted, AbsentSettled, NewEffectConsistent, Unknown }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdoptionStatus { Adopted, AlreadyAdopted }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageStatus { Staged, AlreadyStaged }
#[derive(Debug, PartialEq, Eq)]
pub enum CaptureError {
    TicketMismatch, CommandConflict, CanonicalConflict, PhaseConflict, StaleMark,
    CursorConflict, CounterExhausted, Claim(ClaimError), Unknown,
}

/// A temporary view of the actual cached MESSAGE result, not a checkpoint or a result owner.
pub struct CanonicalCaptureRef<'a, I: Eq> {
    command: &'a CaptureCommand<I>,
    message_record: &'a [u8],
    ledger_event: &'a [u8],
    transaction_outcome: &'a [u8],
    observed: &'a ClaimSnapshot,
}
impl<'a, I: Eq> Copy for CanonicalCaptureRef<'a, I> {}
impl<'a, I: Eq> Clone for CanonicalCaptureRef<'a, I> { fn clone(&self) -> Self { *self } }
impl<'a, I: Eq> CanonicalCaptureRef<'a, I> {
    pub fn new(
        command: &'a CaptureCommand<I>, message_record: &'a [u8], ledger_event: &'a [u8],
        transaction_outcome: &'a [u8], observed: &'a ClaimSnapshot,
    ) -> Result<Self, CaptureError> {
        if message_record.is_empty() || ledger_event.is_empty() || transaction_outcome.is_empty() {
            return Err(CaptureError::CanonicalConflict);
        }
        Ok(Self { command, message_record, ledger_event, transaction_outcome, observed })
    }
    pub fn command(&self) -> &CaptureCommand<I> { self.command }
    pub fn message_record(&self) -> &[u8] { self.message_record }
    pub fn ledger_event(&self) -> &[u8] { self.ledger_event }
    pub fn transaction_outcome(&self) -> &[u8] { self.transaction_outcome }
    pub fn observed(&self) -> &ClaimSnapshot { self.observed }
    fn same_record(&self, other: &Self) -> bool {
        self.command == other.command && self.message_record == other.message_record
            && self.ledger_event == other.ledger_event
            && self.transaction_outcome == other.transaction_outcome && self.observed == other.observed
    }
}
pub enum CanonicalLookup<'a, I: Eq> { Committed(CanonicalCaptureRef<'a, I>), NotFound, Unavailable }

struct MarkBinding {
    instance: Arc<()>,
    ticket: CaptureTicket,
    phase: CapturePhase,
    revision: u64,
    cursor: MessageCursor,
}
pub struct AdoptionMark { binding: MarkBinding, observed: ClaimSnapshot }
pub struct StageMark { binding: MarkBinding, observed: ClaimSnapshot }

/// These flags describe supplied observations; they cannot establish physical task custody.
pub struct PreparedCapture<I: Eq> {
    instance: Arc<()>,
    reservation: ReservationRecord<CaptureCommand<I>>,
    ticket: CaptureTicket,
    transition_revision: u64,
    installed: bool,
    started: bool,
    settled: bool,
    unknown: bool,
    observed: Option<ClaimSnapshot>,
    staged: bool,
    flight_recorded: bool,
}
impl<I: Eq> PreparedCapture<I> {
    pub fn new(command: CaptureCommand<I>, original_ticket: CanonicalId) -> Self {
        let ticket = CaptureTicket {
            operation_id: command.operation_id.clone(), reservation_id: original_ticket.clone(),
            original_owner: command.original_owner.clone(),
        };
        let reservation = ReservationRecord::new(command.operation_id.clone(), original_ticket, command);
        Self { instance: Arc::new(()), reservation, ticket, transition_revision: 0, installed: false, started: false,
            settled: false, unknown: false, observed: None, staged: false, flight_recorded: false }
    }
    pub fn command(&self) -> &CaptureCommand<I> { self.reservation.command() }
    pub fn ticket(&self) -> &CaptureTicket { &self.ticket }
    pub fn phase(&self) -> CapturePhase {
        if self.flight_recorded { CapturePhase::FlightRecorded }
        else if self.staged { CapturePhase::Staged }
        else if self.observed.is_some() { CapturePhase::Adopted }
        else if self.unknown { CapturePhase::Unknown }
        else if self.settled { CapturePhase::Settled }
        else if self.started { CapturePhase::Pending }
        else if self.installed { CapturePhase::WriteInstalled }
        else { CapturePhase::Prepared }
    }
    /// Current unresolved DATA uncertainty, not history. Known settlement or matching
    /// reconciliation without an unsettled original write can resolve it.
    pub fn has_unknown(&self) -> bool { self.unknown }
    pub fn observed(&self) -> Option<&ClaimSnapshot> { self.observed.as_ref() }
    pub fn write_settled(&self) -> bool { self.settled }
    fn check_ticket(&self, ticket: &CaptureTicket) -> Result<(), CaptureError> {
        if ticket == &self.ticket { Ok(()) } else { Err(CaptureError::TicketMismatch) }
    }
    fn next_revision(&self) -> Result<u64, CaptureError> {
        self.transition_revision.checked_add(1).ok_or(CaptureError::CounterExhausted)
    }
    fn cursor(&self) -> MessageCursor {
        self.observed.as_ref().unwrap_or(self.command().expected()).cursor()
    }
    fn binding(&self) -> MarkBinding {
        MarkBinding { instance: Arc::clone(&self.instance), ticket: self.ticket.clone(), phase: self.phase(),
            revision: self.transition_revision, cursor: self.cursor() }
    }
    fn check_binding(&self, binding: &MarkBinding) -> Result<(), CaptureError> {
        if !Arc::ptr_eq(&binding.instance, &self.instance) || binding.ticket != self.ticket || binding.phase != self.phase()
            || binding.revision != self.transition_revision || binding.cursor != self.cursor() {
            Err(CaptureError::StaleMark)
        } else { Ok(()) }
    }
    pub fn mark_write_installed(&mut self, ticket: &CaptureTicket) -> Result<(), CaptureError> {
        self.check_ticket(ticket)?;
        if self.phase() != CapturePhase::Prepared { return Err(CaptureError::PhaseConflict); }
        let revision = self.next_revision()?;
        self.installed = true;
        self.transition_revision = revision;
        Ok(())
    }
    pub fn mark_started(&mut self, ticket: &CaptureTicket) -> Result<(), CaptureError> {
        self.check_ticket(ticket)?;
        if self.phase() != CapturePhase::WriteInstalled { return Err(CaptureError::PhaseConflict); }
        let revision = self.next_revision()?;
        self.started = true;
        self.transition_revision = revision;
        Ok(())
    }
    /// Records the host's actual known-settlement observation, including a repeated
    /// notification. This does not establish a canonical commit, absence or cleanup.
    pub fn mark_write_settled(&mut self, ticket: &CaptureTicket) -> Result<(), CaptureError> {
        self.check_ticket(ticket)?;
        if !self.installed { return Err(CaptureError::PhaseConflict); }
        if self.settled && !self.unknown { return Ok(()); }
        let revision = self.next_revision()?;
        self.reservation.observe_settled();
        self.settled = true;
        self.unknown = false;
        self.transition_revision = revision;
        Ok(())
    }
    pub fn mark_unknown(&mut self, ticket: &CaptureTicket) -> Result<(), CaptureError> {
        self.check_ticket(ticket)?;
        let revision = self.next_revision()?;
        self.reservation.observe_unknown();
        self.unknown = true;
        self.transition_revision = revision;
        Ok(())
    }
    fn validate_record(&self, canonical: CanonicalCaptureRef<'_, I>) -> Result<(), CaptureError> {
        if canonical.command != self.command() { return Err(CaptureError::CommandConflict); }
        let expected = self.command().expected();
        if canonical.observed.head() != expected.head()
            || canonical.observed.head().incarnation() != self.command().original_owner() {
            return Err(CaptureError::CanonicalConflict);
        }
        if canonical.observed.cursor().value() <= expected.cursor().value() {
            return Err(CaptureError::CursorConflict);
        }
        if let Some(observed) = &self.observed {
            if observed != canonical.observed { return Err(CaptureError::CanonicalConflict); }
        }
        Ok(())
    }
    pub fn evaluate_existing(&self, lookup: CanonicalLookup<'_, I>) -> Result<Reconciliation, CaptureError> {
        match lookup {
            CanonicalLookup::Committed(canonical) => {
                self.validate_record(canonical)?;
                Ok(Reconciliation::HistoricalData)
            }
            CanonicalLookup::Unavailable => Ok(Reconciliation::Unknown),
            CanonicalLookup::NotFound => {
                if self.observed.is_some() || self.unknown { Ok(Reconciliation::Unknown) }
                else if self.settled { Ok(Reconciliation::AbsentSettled) }
                else if self.installed || self.started { Ok(Reconciliation::Unknown) }
                else { Ok(Reconciliation::AbsentUnstarted) }
            }
        }
    }
    pub fn assess_new_effect(
        &self, current: &ReducedClaim, actual: &ClaimSnapshot, lookup: CanonicalLookup<'_, I>,
    ) -> Result<Reconciliation, CaptureError> {
        let existing = self.evaluate_existing(lookup)?;
        if existing != Reconciliation::AbsentUnstarted { return Ok(existing); }
        if self.phase() != CapturePhase::Prepared { return Err(CaptureError::PhaseConflict); }
        validate_current(current, actual, self.command().expected()).map_err(CaptureError::Claim)?;
        Ok(Reconciliation::NewEffectConsistent)
    }
    pub fn validate_adoption(
        &self, ticket: &CaptureTicket, cached: CanonicalCaptureRef<'_, I>,
        copied: CanonicalCaptureRef<'_, I>,
    ) -> Result<AdoptionMark, CaptureError> {
        self.check_ticket(ticket)?;
        self.validate_record(cached)?;
        self.validate_record(copied)?;
        if !cached.same_record(&copied) { return Err(CaptureError::CanonicalConflict); }
        Ok(AdoptionMark { binding: self.binding(), observed: cached.observed.clone() })
    }
    pub fn record_adoption(&mut self, mark: AdoptionMark) -> Result<AdoptionStatus, CaptureError> {
        self.check_binding(&mark.binding)?;
        if let Some(observed) = &self.observed {
            if observed != &mark.observed { return Err(CaptureError::CanonicalConflict); }
            // A fresh full-result match resolves uncertainty only without an unsettled write.
            if self.unknown && (self.settled || !self.installed) {
                let revision = self.next_revision()?;
                self.unknown = false;
                self.transition_revision = revision;
            }
            return Ok(AdoptionStatus::AlreadyAdopted);
        }
        let revision = self.next_revision()?;
        self.observed = Some(mark.observed);
        if self.settled || !self.installed { self.unknown = false; }
        self.transition_revision = revision;
        Ok(AdoptionStatus::Adopted)
    }
    pub fn validate_staging(
        &self, ticket: &CaptureTicket, canonical: CanonicalCaptureRef<'_, I>,
    ) -> Result<StageMark, CaptureError> {
        self.check_ticket(ticket)?;
        if self.observed.is_none() { return Err(CaptureError::PhaseConflict); }
        self.validate_record(canonical)?;
        Ok(StageMark { binding: self.binding(), observed: canonical.observed.clone() })
    }
    pub fn record_staged(&mut self, mark: StageMark) -> Result<StageStatus, CaptureError> {
        self.check_binding(&mark.binding)?;
        if self.observed.as_ref() != Some(&mark.observed) { return Err(CaptureError::CanonicalConflict); }
        if self.staged { return Ok(StageStatus::AlreadyStaged); }
        let revision = self.next_revision()?;
        self.staged = true;
        self.transition_revision = revision;
        Ok(StageStatus::Staged)
    }
    pub fn mark_flight_recorded(&mut self, ticket: &CaptureTicket) -> Result<(), CaptureError> {
        self.check_ticket(ticket)?;
        if !self.staged { return Err(CaptureError::PhaseConflict); }
        if self.flight_recorded { return Ok(()); }
        let revision = self.next_revision()?;
        self.flight_recorded = true;
        self.transition_revision = revision;
        Ok(())
    }
}

pub struct CaptureProgress { cursor: MessageCursor, final_tail_staged: bool, domain: Option<ClaimDomain> }
impl CaptureProgress {
    pub fn new(actual_initial_cursor: MessageCursor) -> Self {
        Self { cursor: actual_initial_cursor, final_tail_staged: false, domain: None }
    }
    pub fn accept_staged<I: Eq>(&mut self, prepared: &PreparedCapture<I>) -> Result<(), CaptureError> {
        if self.final_tail_staged || !prepared.staged { return Err(CaptureError::PhaseConflict); }
        let observed = prepared.observed.as_ref().ok_or(CaptureError::PhaseConflict)?;
        if prepared.command().expected().cursor() != self.cursor
            || observed.cursor().value() <= self.cursor.value() {
            return Err(CaptureError::CursorConflict);
        }
        let domain = prepared.command().expected().head().domain();
        if self.domain.as_ref().is_some_and(|original| original != domain) {
            return Err(CaptureError::CursorConflict);
        }
        if self.domain.is_none() { self.domain = Some(domain.clone()); }
        self.cursor = observed.cursor();
        self.final_tail_staged = prepared.command().kind() == CaptureKind::FinalTail;
        Ok(())
    }
    pub fn cursor(&self) -> MessageCursor { self.cursor }
    pub fn is_final_tail_staged(&self) -> bool { self.final_tail_staged }
}
