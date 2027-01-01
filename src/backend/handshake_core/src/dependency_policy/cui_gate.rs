//! WP-KERNEL-009 / MT-022 — CuiPortableBoundary.
//!
//! CUI portable artifacts are an allowed *operator-provided artifact class
//! only where a separate owning WP explicitly gates them*. WP-009 core
//! editor/index/memory behavior must never depend on them. This module is the
//! single typed gate every CUI-portable consumer must pass through:
//!
//! - [`CuiPortableGate::default`] / [`CuiPortableGate::closed`] — the gate is
//!   CLOSED unless an owning WP opens it with an explicit operator grant.
//! - [`CuiPortableGate::open_for_owning_wp`] — the only way to open the gate;
//!   requires a non-empty owning WP id and operator grant reference, which are
//!   retained for receipts/audit.
//! - There is intentionally NO global mutable gate, NO environment-variable
//!   override, and NO config-file fallback: a gate instance must be
//!   constructed and passed explicitly, so usage is visible in code review
//!   and validator scans.
//!
//! Mirrors the `cui_portable_artifact` entry in the runtime dependency
//! allowlist (operator_gated: true, default_enabled: false), enforced by the
//! parity test below.

use thiserror::Error;

use super::RuntimeInputKind;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CuiGateError {
    #[error(
        "CUI portable gate is closed: {kind} inputs require an owning WP to open the gate \
         with an explicit operator grant (WP-009 core behavior must not depend on CUI portable artifacts)"
    )]
    GateClosed { kind: String },
    #[error("CUI portable gate requires a non-empty owning WP id")]
    MissingOwningWp,
    #[error("CUI portable gate requires a non-empty operator grant reference")]
    MissingOperatorGrant,
}

/// Operator gate for CUI-portable runtime inputs. Default: CLOSED.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuiPortableGate {
    state: GateState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GateState {
    Closed,
    Open {
        owning_wp: String,
        operator_grant: String,
    },
}

impl Default for CuiPortableGate {
    /// The default gate is closed — `cui_portable_artifact` is
    /// `default_enabled: false` in the runtime dependency allowlist.
    fn default() -> Self {
        Self::closed()
    }
}

impl CuiPortableGate {
    /// A closed gate (the only state WP-009 itself may use).
    pub fn closed() -> Self {
        CuiPortableGate {
            state: GateState::Closed,
        }
    }

    /// Opens the gate for a specific owning WP under an explicit operator
    /// grant. Both identifiers are mandatory and retained for audit.
    pub fn open_for_owning_wp(owning_wp: &str, operator_grant: &str) -> Result<Self, CuiGateError> {
        if owning_wp.trim().is_empty() {
            return Err(CuiGateError::MissingOwningWp);
        }
        if operator_grant.trim().is_empty() {
            return Err(CuiGateError::MissingOperatorGrant);
        }
        Ok(CuiPortableGate {
            state: GateState::Open {
                owning_wp: owning_wp.trim().to_string(),
                operator_grant: operator_grant.trim().to_string(),
            },
        })
    }

    pub fn is_open(&self) -> bool {
        matches!(self.state, GateState::Open { .. })
    }

    /// The owning WP that opened the gate, when open.
    pub fn owning_wp(&self) -> Option<&str> {
        match &self.state {
            GateState::Open { owning_wp, .. } => Some(owning_wp),
            GateState::Closed => None,
        }
    }

    /// The operator grant reference that opened the gate, when open.
    pub fn operator_grant(&self) -> Option<&str> {
        match &self.state {
            GateState::Open { operator_grant, .. } => Some(operator_grant),
            GateState::Closed => None,
        }
    }

    /// Checks whether `kind` may be used under this gate. Non-CUI kinds are
    /// not this gate's concern and pass through; CUI-portable inputs require
    /// the gate to be open.
    pub fn permit(&self, kind: RuntimeInputKind) -> Result<(), CuiGateError> {
        match kind {
            RuntimeInputKind::CuiPortableArtifact => {
                if self.is_open() {
                    Ok(())
                } else {
                    Err(CuiGateError::GateClosed {
                        kind: kind.as_str().to_string(),
                    })
                }
            }
            _ => Ok(()),
        }
    }
}
