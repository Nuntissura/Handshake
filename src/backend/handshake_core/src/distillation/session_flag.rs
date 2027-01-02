//! MT-121: Distillation session-close flag wiring.
//!
//! Per AC-DISTILL-OPT-IN + operator decision Q-DISTILL-CORPUS:
//! `governed_sessions.distill_corpus` is a per-session BOOLEAN that the
//! operator sets at session close. Default is `false`. The
//! [`SessionFlagStore`] trait is the seam for the embedded store. No
//! implementation of it exists in the product yet.
//!
//! Operator-signature is required (HBR-INT-006: governance obligation
//! on session metadata writes). The signature is opaque to this
//! module; it is forwarded into the [`SessionFlagWriteRecord`] for the
//! flight recorder to audit.
//!
//! Adult-production discipline (GLOBAL-PRODUCTION-002..009): the
//! session-close UI surface (rendered by cluster-X follow-on) shows
//! the technical statement of consent only — "Include this session in
//! distillation corpus" — and never moralises, censors, or rewords.

use thiserror::Error;

/// One persisted toggle. Stored under (session_id) -> flag value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DistillSessionFlag {
    pub session_id: String,
    pub distill_corpus: bool,
    pub updated_at_utc: String,
    pub updated_by_operator_signature: String,
}

/// Audit record forwarded to the flight recorder after a write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionFlagWriteRecord {
    pub session_id: String,
    pub previous_flag: bool,
    pub new_flag: bool,
    pub operator_signature: String,
    pub written_at_utc: String,
}

#[derive(Debug, Error)]
pub enum SessionFlagError {
    #[error("session_id must not be empty")]
    EmptySessionId,
    #[error("operator_signature must not be empty (HBR-INT-006 governance obligation)")]
    EmptySignature,
    #[error("session flag storage error: {0}")]
    Storage(String),
}

/// Storage abstraction. The embedded-store adapter that reads/writes
/// `governed_sessions.distill_corpus` does not exist yet.
///
/// `list_opted_in` returns every session row where `distill_corpus = true`,
/// sorted by `updated_at_utc DESC` per AC-DISTILL-OPT-IN queue ordering.
pub trait SessionFlagStore {
    fn read(&self, session_id: &str) -> Result<Option<DistillSessionFlag>, SessionFlagError>;
    fn write(&self, flag: DistillSessionFlag) -> Result<(), SessionFlagError>;
    fn list_opted_in(&self) -> Result<Vec<DistillSessionFlag>, SessionFlagError>;
}

/// Default-deny: if the session has no row, the flag is `false`.
/// MT-119 `CorpusExtractor` gates extraction on this value.
pub fn get_distill_flag(
    store: &dyn SessionFlagStore,
    session_id: &str,
) -> Result<bool, SessionFlagError> {
    if session_id.trim().is_empty() {
        return Err(SessionFlagError::EmptySessionId);
    }
    Ok(store
        .read(session_id)?
        .map(|f| f.distill_corpus)
        .unwrap_or(false))
}

/// Operator-driven mark. Requires a non-empty operator_signature per
/// HBR-INT-006. Returns the audit record for the flight recorder.
pub fn mark_for_distillation(
    store: &dyn SessionFlagStore,
    session_id: &str,
    flag: bool,
    operator_signature: &str,
    now_utc: &str,
) -> Result<SessionFlagWriteRecord, SessionFlagError> {
    if session_id.trim().is_empty() {
        return Err(SessionFlagError::EmptySessionId);
    }
    if operator_signature.trim().is_empty() {
        return Err(SessionFlagError::EmptySignature);
    }
    let previous_flag = store
        .read(session_id)?
        .map(|f| f.distill_corpus)
        .unwrap_or(false);
    store.write(DistillSessionFlag {
        session_id: session_id.to_string(),
        distill_corpus: flag,
        updated_at_utc: now_utc.to_string(),
        updated_by_operator_signature: operator_signature.to_string(),
    })?;
    Ok(SessionFlagWriteRecord {
        session_id: session_id.to_string(),
        previous_flag,
        new_flag: flag,
        operator_signature: operator_signature.to_string(),
        written_at_utc: now_utc.to_string(),
    })
}
