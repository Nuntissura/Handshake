//! Typed error surface for the swarm orchestration coordinator.
//!
//! Every refusal path the coordinator can take returns a typed [`SwarmError`]
//! variant rather than silently exceeding a bound, panicking, or returning a
//! stringly-typed catch-all. The variants are the contract the tests and
//! downstream wiring assert against (concurrency cap, lifetime ceiling, budget
//! exhaustion, breaker suppression, unknown instance, bad state transition).

use thiserror::Error;

use super::ids::ModelInstanceId;
use super::state::ModelSessionState;

pub use handshake_swarm_breaker::SwarmErrorClass;

#[derive(Debug, Error)]
pub enum SwarmError {
    /// The per-run concurrency semaphore is fully subscribed; spawning would
    /// exceed `max_concurrent`. Caller should back off and retry, NOT force.
    #[error("SWARM_CONCURRENCY_CAP_REACHED: {in_flight} of {cap} permits in use")]
    ConcurrencyCapReached { in_flight: usize, cap: usize },

    /// The monotonic lifetime spawn counter reached its hard ceiling
    /// (HBR-SWARM-002 loop-cap semantics). This is terminal for the run — the
    /// budget of *total* spawns is spent and cannot be replenished.
    #[error("SWARM_LIFETIME_SPAWN_CEILING_REACHED: spawned {spawned} reached ceiling {ceiling}")]
    LifetimeSpawnCeilingReached { spawned: u64, ceiling: u64 },

    /// A non-spawn budget dimension (tokens / cost) is exhausted.
    #[error("SWARM_BUDGET_EXHAUSTED: dimension={dimension}")]
    BudgetExhausted { dimension: String },

    /// The failure-fingerprint circuit breaker is open for the supplied
    /// signature; spawns/retries that would carry this signature are
    /// suppressed until the cooldown elapses. `detail` is empty, or says what
    /// else went wrong with the launch that opened the breaker.
    #[error(
        "SWARM_BREAKER_OPEN: signature={signature} cooldown_remaining_ms={cooldown_remaining_ms}{detail}"
    )]
    BreakerOpen {
        signature: String,
        cooldown_remaining_ms: u128,
        detail: String,
    },

    #[error("SWARM_UNKNOWN_INSTANCE: {0}")]
    UnknownInstance(ModelInstanceId),

    #[error("SWARM_DUPLICATE_INSTANCE: {0}")]
    DuplicateInstance(ModelInstanceId),

    #[error("SWARM_CHECKOUT_LEASE_CONFLICT: {key_kind}={key}")]
    CheckoutLeaseConflict { key_kind: String, key: String },

    #[error("SWARM_CHECKOUT_LEASE_FAILED: {0}")]
    CheckoutLeaseFailed(String),

    #[error("SWARM_INVALID_STATE_TRANSITION: {from:?} -> {to:?}")]
    InvalidStateTransition {
        from: ModelSessionState,
        to: ModelSessionState,
    },

    /// The injected [`super::factory::ModelSessionFactory`] failed to create a
    /// live session. Carries the underlying message for fingerprinting.
    #[error("SWARM_FACTORY_FAILED: {0}")]
    FactoryFailed(String),

    /// A spawn targeted a provider lane (cloud BYOK / official CLI) whose
    /// runtime prerequisites are absent at spawn time — most commonly no
    /// operator API key in the secrets vault, or the official CLI binary not on
    /// PATH. This is a genuine runtime condition, NOT a fake/placeholder: the
    /// lane is architecturally wired but the operator has not configured it.
    #[error("SWARM_PROVIDER_NOT_CONFIGURED: provider={provider} detail={detail}")]
    ProviderNotConfigured { provider: String, detail: String },

    #[error("SWARM_RECLAIM_FAILED: {0}")]
    ReclaimFailed(String),

    #[error("SWARM_LEDGER_FAILED: {0}")]
    LedgerFailed(String),

    #[error("SWARM_EVENT_SINK_FAILED: {0}")]
    EventSinkFailed(String),

    /// A routing cancel is stored, but the cleanup of these sessions of the execution failed, so they may still run.
    /// The same cancel again retries it. `cancelled` is false when the execution already had another end, which a
    /// cancel keeps. A session that was not registered yet is never named, see `cancel_routing_execution`.
    #[error("SWARM_ROUTING_CANCEL_CLEANUP_INCOMPLETE: {detail}")]
    RoutingCancelCleanupIncomplete {
        cancelled: bool,
        instance_ids: Vec<ModelInstanceId>,
        detail: String,
    },

    #[error("SWARM_CANCELLED")]
    Cancelled,

    #[error("SWARM_INTERNAL: {0}")]
    Internal(String),
}

impl SwarmError {
    /// Coarse, stable error class for circuit-breaker fingerprinting.
    pub fn class(&self) -> SwarmErrorClass {
        match self {
            Self::ConcurrencyCapReached { .. } => SwarmErrorClass::ConcurrencyCapReached,
            Self::LifetimeSpawnCeilingReached { .. } => {
                SwarmErrorClass::LifetimeSpawnCeilingReached
            }
            Self::BudgetExhausted { .. } => SwarmErrorClass::BudgetExhausted,
            Self::BreakerOpen { .. } => SwarmErrorClass::BreakerOpen,
            Self::UnknownInstance(_) => SwarmErrorClass::UnknownInstance,
            Self::DuplicateInstance(_) => SwarmErrorClass::DuplicateInstance,
            Self::CheckoutLeaseConflict { .. } | Self::CheckoutLeaseFailed(_) => {
                SwarmErrorClass::CheckoutLeaseUnavailable
            }
            Self::InvalidStateTransition { .. } => SwarmErrorClass::InvalidStateTransition,
            Self::FactoryFailed(_) => SwarmErrorClass::FactoryFailed,
            Self::ProviderNotConfigured { .. } => SwarmErrorClass::ProviderNotConfigured,
            Self::ReclaimFailed(_) => SwarmErrorClass::ReclaimFailed,
            Self::LedgerFailed(_) | Self::RoutingCancelCleanupIncomplete { .. } => {
                SwarmErrorClass::LedgerFailed
            }
            Self::EventSinkFailed(_) => SwarmErrorClass::EventSinkFailed,
            Self::Cancelled => SwarmErrorClass::Cancelled,
            Self::Internal(_) => SwarmErrorClass::Internal,
        }
    }

    /// The free-form detail carried by the error, used (truncated) as the
    /// second half of the failure fingerprint. Bounded variants without a
    /// message contribute an empty detail so the class alone keys them.
    pub fn detail(&self) -> &str {
        match self {
            Self::FactoryFailed(m)
            | Self::CheckoutLeaseFailed(m)
            | Self::ReclaimFailed(m)
            | Self::LedgerFailed(m)
            | Self::EventSinkFailed(m)
            | Self::Internal(m) => m,
            Self::BudgetExhausted { dimension } => dimension,
            Self::ProviderNotConfigured { detail, .. }
            | Self::RoutingCancelCleanupIncomplete { detail, .. } => detail,
            _ => "",
        }
    }

    /// The code of a launch that a limit refused. The app shows it where the launch was started, so each code
    /// names its limit.
    pub fn limit_code(&self) -> Option<&'static str> {
        match self {
            Self::ConcurrencyCapReached { .. } => Some("limit_of_sessions_at_once_reached"),
            Self::LifetimeSpawnCeilingReached { .. } => Some("limit_of_sessions_started_in_total_reached"),
            Self::BudgetExhausted { dimension } => Some(match dimension.as_str() {
                "tokens" => "token_limit_reached",
                "cost" => "cost_limit_reached",
                "cost_unmeasured" => "cost_limit_set_and_this_provider_reports_no_cost",
                "committed_memory" => "memory_limit_reached",
                "committed_memory_unestimated" => "memory_limit_set_and_model_size_unknown",
                "work_units" => "limit_of_microtasks_at_once_reached",
                "cold_start" => "limit_of_models_starting_at_once_reached",
                _ => "resource_limit_reached",
            }),
            _ => None,
        }
    }

    /// Whether this error is a *capacity / budget* refusal (caller backs off)
    /// rather than a *failure* (counts toward the circuit breaker). Capacity
    /// refusals must NOT feed the breaker, or normal saturation would trip it.
    pub fn is_capacity_refusal(&self) -> bool {
        matches!(
            self,
            Self::ConcurrencyCapReached { .. }
                | Self::LifetimeSpawnCeilingReached { .. }
                | Self::BudgetExhausted { .. }
                | Self::BreakerOpen { .. }
                | Self::CheckoutLeaseConflict { .. }
        )
    }
}

pub type SwarmResult<T> = Result<T, SwarmError>;
