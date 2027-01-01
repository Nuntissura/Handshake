//! MTE Retry Budget (companion to MT-052 / MT-054 / MT-059).
//!
//! Captures the per-MT retry budget the MTE scheduler consults when an
//! attempt fails or is blocked with `MteBlockedHandling::Retry`. The budget
//! is *not* a `kb003_promotion` concept; it is the scheduler-level policy
//! that decides whether to backoff-and-retry, escalate, or hold.
//!
//! Why this lives next to `mte_blocked_taxonomy.rs`: handled-by-retry
//! reasons (`CapacityExceeded`, transient `StorageFailure`) flow through
//! this budget; handled-by-gate or handled-by-escalation reasons do not.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BackoffStrategy {
    Constant,
    Linear,
    Exponential,
}

impl BackoffStrategy {
    /// Compute backoff seconds for `attempt` (0-indexed) with `base`.
    pub fn backoff_seconds(&self, base: u32, attempt: u32) -> u32 {
        match self {
            Self::Constant => base,
            Self::Linear => base.saturating_mul(attempt.saturating_add(1)),
            Self::Exponential => {
                // base * 2^attempt, clamped to u32 range without overflow.
                let shift = attempt.min(31);
                base.saturating_mul(1u32.checked_shl(shift).unwrap_or(u32::MAX))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MteRetryBudgetV1 {
    pub schema_version: String,
    pub max_attempts: u32,
    pub base_backoff_seconds: u32,
    pub backoff_strategy: BackoffStrategy,
}

impl MteRetryBudgetV1 {
    pub const SCHEMA_VERSION: &'static str = "hsk.kernel.mte.retry_budget@1";

    pub fn new(
        max_attempts: u32,
        base_backoff_seconds: u32,
        backoff_strategy: BackoffStrategy,
    ) -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION.to_string(),
            max_attempts,
            base_backoff_seconds,
            backoff_strategy,
        }
    }

    pub fn default_lane() -> Self {
        Self::new(3, 5, BackoffStrategy::Exponential)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MteRetryVerdict {
    Allow {
        next_attempt: u32,
        backoff_seconds: u32,
    },
    Declined {
        reason: &'static str,
    },
}

impl MteRetryVerdict {
    pub fn allows_retry(&self) -> bool {
        matches!(self, Self::Allow { .. })
    }
}

pub struct MteRetryBudgetCheck;

impl MteRetryBudgetCheck {
    /// Decide whether `attempts_so_far` permits another retry under `budget`.
    pub fn evaluate(budget: &MteRetryBudgetV1, attempts_so_far: u32) -> MteRetryVerdict {
        if attempts_so_far >= budget.max_attempts {
            return MteRetryVerdict::Declined {
                reason: "retry budget exhausted",
            };
        }
        MteRetryVerdict::Allow {
            next_attempt: attempts_so_far.saturating_add(1),
            backoff_seconds: budget
                .backoff_strategy
                .backoff_seconds(budget.base_backoff_seconds, attempts_so_far),
        }
    }
}
