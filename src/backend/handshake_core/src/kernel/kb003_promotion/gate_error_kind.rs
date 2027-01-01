//! H4 fix (KB003 remediation): normalised storage-error taxonomy used by
//! `PromotionRejectionReason::canonical_hash_projection`.
//!
//! `PromotionRejectionReason::StorageFailure` carries `storage_error: String`
//! which contains transient line numbers, connection-id fragments, server
//! timestamps, and other wobble that varies between retries. Including that
//! raw string in `payload_hash` caused two retries of the SAME logical
//! failure to produce DIFFERENT hashes and thus false
//! `Kb003StorageError::IdempotencyConflict` reports.
//!
//! Solution: bucket every storage error into a small, stable enum. A
//! deadlock retried looks like a deadlock; a unique-violation retried looks
//! like a unique-violation; raw text differences are absorbed.
//!
//! The full raw error string is still surfaced for observability via
//! `PromotionReceiptV1::storage_error_detail` (non-hashed).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum NormalisedStorageErrorKind {
    Deadlock,
    UniqueViolation,
    ConnectionLost,
    SerializationFailure,
    IntegrityViolation,
    Unknown,
}

impl NormalisedStorageErrorKind {
    /// Classify by a pre-extracted error message. Same algorithm as
    /// `classify_storage_error` but avoids the `&dyn std::error::Error`
    /// allocation when the caller already has a `String`.
    pub fn classify_message(msg: &str) -> Self {
        let lower = msg.to_ascii_lowercase();
        if lower.contains("deadlock") {
            return Self::Deadlock;
        }
        if lower.contains("unique") || lower.contains("duplicate key") {
            return Self::UniqueViolation;
        }
        if lower.contains("connection")
            && (lower.contains("lost") || lower.contains("closed") || lower.contains("refused"))
        {
            return Self::ConnectionLost;
        }
        if lower.contains("serialization") || lower.contains("could not serialize") {
            return Self::SerializationFailure;
        }
        if lower.contains("foreign key")
            || lower.contains("integrity")
            || lower.contains("not-null")
        {
            return Self::IntegrityViolation;
        }
        Self::Unknown
    }
}

/// Classify a `std::error::Error` into a `NormalisedStorageErrorKind`. Kept
/// as a free function (per H4 contract) and as a method on the enum so
/// callers can pick whichever form is more convenient.
pub fn classify_storage_error(e: &dyn std::error::Error) -> NormalisedStorageErrorKind {
    NormalisedStorageErrorKind::classify_message(&e.to_string())
}
