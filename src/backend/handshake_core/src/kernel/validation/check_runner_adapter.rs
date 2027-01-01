//! MT-042 (revised) Validation Check-Runner Adapter.
//!
//! Acceptance (MT-042): "no reuse of Product GovernanceCheckRunner —
//! validation introduces its own DescriptorAllowlist abstraction instead." The
//! original wording is satisfied by *avoiding the parallel runner*, not by
//! adding a second one. This adapter is how KB003 validation dispatches all
//! descriptor executions through the existing product
//! [`crate::governance_check_runner::CheckRunner`]; the
//! [`super::descriptor::DescriptorAllowlist`] is held as an *internal*
//! admission gate, never as an independently-callable parallel runner.
//!
//! Two-stage flow:
//!   1. **Admit** via the allowlist: descriptors whose `name()` is not present
//!      surface the typed `DescriptorAdmissionError::NotInAllowlist` denial.
//!   2. **Dispatch** via `CheckRunner::run_check`, wrapping the validation
//!      descriptor in the product's existing [`CheckDescriptor`] shape (no
//!      new envelope invented) and mapping the returned [`CheckResult`] into
//!      [`ValidationStatus`] through the constructors in
//!      [`super::status`].
//!
//! The adapter is the ONLY public KB003 surface that may execute a
//! `ValidationDescriptor`. Direct `descriptor.evaluate(...)` calls are
//! reserved for descriptor-internal unit tests.

use std::sync::Arc;

use uuid::Uuid;

use crate::governance_check_runner::{CheckDescriptor, CheckResult, CheckRunner, CheckRunnerError};

use super::descriptor::{DescriptorAdmissionError, DescriptorAllowlist, ValidationDescriptor};
use super::report::DescriptorOutcome;
use super::status::ValidationStatus;

/// Context the validation runner passes alongside each descriptor dispatch.
///
/// Mirrors the inputs the product `CheckRunner::run_check` requires
/// (`session_id`, capability grants) so callers do not need to know the inner
/// runner's signature.
#[derive(Debug, Clone)]
pub struct ValidationContext {
    pub session_id: Uuid,
    pub granted_capabilities: Vec<String>,
    /// `check_kind` is the product runner's classification tag (e.g.
    /// `"validation.descriptor"`, `"validation.advisory"`). Used by the
    /// product runner's metrics + tool-capability gate.
    pub check_kind: String,
}

impl ValidationContext {
    pub fn new(session_id: Uuid, check_kind: impl Into<String>) -> Self {
        Self {
            session_id,
            granted_capabilities: Vec::new(),
            check_kind: check_kind.into(),
        }
    }

    pub fn with_capabilities(mut self, caps: Vec<String>) -> Self {
        self.granted_capabilities = caps;
        self
    }
}

#[derive(Debug)]
pub enum ValidationCheckRunnerError {
    /// Descriptor name is not present in the adapter's allowlist.
    Admission(DescriptorAdmissionError),
    /// Product `CheckRunner` rejected or failed the dispatch.
    Dispatch(CheckRunnerError),
    /// `CheckResult` was structurally well-formed but the body could not be
    /// projected into a `ValidationStatus` (e.g. empty `reason`).
    StatusProjection(&'static str),
}

impl std::fmt::Display for ValidationCheckRunnerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Admission(e) => write!(f, "admission: {e}"),
            Self::Dispatch(e) => write!(f, "dispatch: {e}"),
            Self::StatusProjection(detail) => write!(f, "status_projection: {detail}"),
        }
    }
}

impl std::error::Error for ValidationCheckRunnerError {}

/// Adapter that admits a descriptor against an allowlist and then dispatches
/// the actual check through the shared product `CheckRunner`.
pub struct ValidationCheckRunner {
    inner: Arc<CheckRunner>,
    allowlist: DescriptorAllowlist,
}

impl ValidationCheckRunner {
    pub fn new(inner: Arc<CheckRunner>, allowlist: DescriptorAllowlist) -> Self {
        Self { inner, allowlist }
    }

    /// Read-only accessor for the inner allowlist (kept private elsewhere by
    /// design — callers must dispatch through `execute()`, never re-implement
    /// admission outside this adapter).
    pub fn allowlist(&self) -> &DescriptorAllowlist {
        &self.allowlist
    }

    /// Admit, dispatch, and project the result into a `DescriptorOutcome` ready
    /// for `ValidationReport::push`.
    pub async fn execute(
        &self,
        descriptor: &dyn ValidationDescriptor,
        ctx: &ValidationContext,
    ) -> Result<DescriptorOutcome, ValidationCheckRunnerError> {
        // (1) Allowlist admission gate. NotInAllowlist surfaces verbatim.
        self.allowlist
            .admit(descriptor)
            .map_err(ValidationCheckRunnerError::Admission)?;

        // (2) Wrap the validation descriptor in the product's existing
        //     CheckDescriptor envelope — no new shape is invented.
        let check_descriptor =
            CheckDescriptor::new(Uuid::now_v7(), descriptor.name(), ctx.check_kind.clone());

        // (3) Dispatch through the SHARED runner so KB003 inherits its
        //     timeout, flight-recorder events, and capability-gate semantics.
        let result = self
            .inner
            .run_check(check_descriptor, ctx.session_id, &ctx.granted_capabilities)
            .await
            .map_err(ValidationCheckRunnerError::Dispatch)?;

        // (4) Project CheckResult -> ValidationStatus via the canonical
        //     constructors in `status.rs`. Never construct ValidationStatus
        //     variants directly here.
        let status = check_result_to_validation_status(&result)
            .map_err(ValidationCheckRunnerError::StatusProjection)?;

        Ok(DescriptorOutcome::from_descriptor(descriptor, status))
    }
}

/// Canonical projection from product `CheckResult` to KB003 `ValidationStatus`.
/// Lives at module scope (not inside an `impl`) so the mapping rule is
/// inspectable from one place.
fn check_result_to_validation_status(
    result: &CheckResult,
) -> Result<ValidationStatus, &'static str> {
    match result {
        CheckResult::Pass(_) => Ok(ValidationStatus::pass()),
        CheckResult::Fail(details) => ValidationStatus::fail(details.reason.clone())
            .map_err(|_| "Fail.reason was empty after CheckResult projection"),
        CheckResult::Blocked(details) => ValidationStatus::blocked(details.reason.clone())
            .map_err(|_| "Blocked.reason was empty after CheckResult projection"),
        CheckResult::AdvisoryOnly(details) => ValidationStatus::advisory(details.note.clone())
            .map_err(|_| "AdvisoryOnly.note was empty after CheckResult projection"),
        CheckResult::Unsupported(details) => {
            // `CheckUnsupportedDetails` carries both `check_kind` and `reason`;
            // KB003 surfaces the runner's reason as the `adapter` label so
            // downstream consumers see *what* refused, not *which class*.
            ValidationStatus::unsupported(details.reason.clone())
                .map_err(|_| "Unsupported.reason was empty after CheckResult projection")
        }
    }
}

// ---------------------------------------------------------------------------
// Inline tests (MT-042 acceptance — admit path, denial path, dispatch path)
// ---------------------------------------------------------------------------
