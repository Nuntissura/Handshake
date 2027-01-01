//! MT-027 Cancellation and Timeout.
//!
//! Acceptance (MT-027.json): "add cancellation and timeout handling.
//! Acceptance: cancelled runs cannot promote and have typed terminal state."
//!
//! Two cooperative primitives:
//!   * `CancellationToken` — thread-safe boolean flag a watcher can flip to
//!     request cancellation.
//!   * `TimeoutClock` — deterministic, injectable wall-time source (so tests
//!     can advance time without sleeping).
//!
//! `terminate_run` folds both into a single decision that drops the run into
//! the `Rejected` terminal state with a typed cause (`CancelledByOperator`,
//! `WallTimeoutExpired`, `CpuTimeoutExpired`). The terminal state plus the
//! `RunPromotionGuard` ensures cancelled or timed-out runs can never enter a
//! promotion path: `RunPromotionGuard::is_promotable(run)` returns `false` for
//! any non-`Completed` status, and the dedicated `assert_promotable` returns a
//! typed denial when called against a cancelled run.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::denial::{DenialKind, SandboxDenialRecordV1};
use super::run::{SandboxRunStatus, SandboxRunV1};

#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    inner: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.inner.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.inner.load(Ordering::SeqCst)
    }
}

/// Injectable monotonic clock. Production uses `Instant::now()`-backed
/// implementations; tests use `ManualClock` so deadlines fire deterministically.
pub trait TimeoutClock: Send + Sync {
    fn elapsed_since_start(&self) -> Duration;
}

pub struct ManualClock {
    elapsed: std::sync::Mutex<Duration>,
}

impl ManualClock {
    pub fn new(initial: Duration) -> Self {
        Self {
            elapsed: std::sync::Mutex::new(initial),
        }
    }
    pub fn advance(&self, delta: Duration) {
        let mut e = self.elapsed.lock().unwrap();
        *e += delta;
    }
    pub fn set(&self, value: Duration) {
        *self.elapsed.lock().unwrap() = value;
    }
}

impl TimeoutClock for ManualClock {
    fn elapsed_since_start(&self) -> Duration {
        *self.elapsed.lock().unwrap()
    }
}

/// Production wall-clock implementation of `TimeoutClock`. Anchors at the
/// `Instant` captured when constructed and reports monotonic elapsed time via
/// `Instant::elapsed`.
pub struct RealtimeClock {
    started_at: std::time::Instant,
}

impl RealtimeClock {
    pub fn new() -> Self {
        Self {
            started_at: std::time::Instant::now(),
        }
    }
}

impl Default for RealtimeClock {
    fn default() -> Self {
        Self::new()
    }
}

impl TimeoutClock for RealtimeClock {
    fn elapsed_since_start(&self) -> Duration {
        self.started_at.elapsed()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TerminalCause {
    CompletedOk,
    CancelledByOperator,
    WallTimeoutExpired,
    CpuTimeoutExpired,
}

/// Combined termination decision; mutates `run.status` to the appropriate
/// terminal state and returns a typed cause.
pub fn terminate_run(
    run: &mut SandboxRunV1,
    token: &CancellationToken,
    clock: &dyn TimeoutClock,
    wall_timeout: Option<Duration>,
    cpu_timeout: Option<Duration>,
    cpu_elapsed: Option<Duration>,
) -> TerminalCause {
    // M3 fix: re-entry against an already-terminal run must return the
    // ORIGINAL cause stored on the run, never a fabricated
    // `CancelledByOperator`. Persistence of the cause happens below on the
    // first terminal transition.
    if run.status.is_terminal() {
        return run
            .terminal_cause
            .clone()
            .unwrap_or(TerminalCause::CompletedOk);
    }
    if token.is_cancelled() {
        run.status = SandboxRunStatus::Rejected;
        run.finished_at_utc = Some(chrono::Utc::now());
        run.terminal_cause = Some(TerminalCause::CancelledByOperator);
        return TerminalCause::CancelledByOperator;
    }
    if let Some(timeout) = wall_timeout {
        if clock.elapsed_since_start() >= timeout {
            run.status = SandboxRunStatus::Rejected;
            run.finished_at_utc = Some(chrono::Utc::now());
            run.terminal_cause = Some(TerminalCause::WallTimeoutExpired);
            return TerminalCause::WallTimeoutExpired;
        }
    }
    if let (Some(timeout), Some(elapsed)) = (cpu_timeout, cpu_elapsed) {
        if elapsed >= timeout {
            run.status = SandboxRunStatus::Rejected;
            run.finished_at_utc = Some(chrono::Utc::now());
            run.terminal_cause = Some(TerminalCause::CpuTimeoutExpired);
            return TerminalCause::CpuTimeoutExpired;
        }
    }
    TerminalCause::CompletedOk
}

/// Promotion guard: nothing that did not reach `Completed` may promote.
pub struct RunPromotionGuard;

impl RunPromotionGuard {
    pub fn is_promotable(run: &SandboxRunV1) -> bool {
        matches!(run.status, SandboxRunStatus::Completed)
    }

    pub fn assert_promotable(run: &SandboxRunV1) -> Result<(), SandboxDenialRecordV1> {
        if Self::is_promotable(run) {
            return Ok(());
        }
        Err(SandboxDenialRecordV1::new(
            run.run_id.0.clone(),
            run.policy_version_id.clone(),
            DenialKind::AuthorityModeRefused,
            None,
            format!("promote run `{}`", run.run_id.0),
            format!(
                "run status `{}` is not COMPLETED; promotion refused",
                run.status.as_str()
            ),
        ))
    }
}
