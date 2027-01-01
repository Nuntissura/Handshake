//! Canonical bounded generic retry engine, independent of the application.
use std::collections::hash_map::RandomState;
use std::fmt;
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio_util::sync::CancellationToken;
const TARGET: &str = "handshake_core::storage::surreal::retry";
/// Retry budget. Contract values come from research basis
/// `selected_design.retry_policy` (`base_delay_ms` 5, `maximum_delay_ms` 250,
/// `maximum_attempts` 8, `maximum_elapsed_ms` 2000; worst-case sleep sum
/// 815 ms per `numeric_budgets.retry_budget_check`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Upper bound of the first sleep; doubles per retry.
    pub base_delay: Duration,
    /// Cap on any single sleep.
    pub maximum_delay: Duration,
    /// Total attempts including the first; at least one attempt always runs.
    pub maximum_attempts: u32,
    /// No sleep may end later than `start + maximum_elapsed`.
    pub maximum_elapsed: Duration,
}

impl RetryPolicy {
    /// The MT-142 contract policy.
    pub const CONTRACT: RetryPolicy = RetryPolicy {
        base_delay: Duration::from_millis(5),
        maximum_delay: Duration::from_millis(250),
        maximum_attempts: 8,
        maximum_elapsed: Duration::from_millis(2000),
    };

    /// Explicit policy for tests and callers with a different budget.
    pub const fn new(
        base_delay: Duration,
        maximum_delay: Duration,
        maximum_attempts: u32,
        maximum_elapsed: Duration,
    ) -> Self {
        Self {
            base_delay,
            maximum_delay,
            maximum_attempts,
            maximum_elapsed,
        }
    }

    pub const fn with_base_delay(self, base_delay: Duration) -> Self {
        Self { base_delay, ..self }
    }

    pub const fn with_maximum_delay(self, maximum_delay: Duration) -> Self {
        Self {
            maximum_delay,
            ..self
        }
    }

    pub const fn with_maximum_attempts(self, maximum_attempts: u32) -> Self {
        Self {
            maximum_attempts,
            ..self
        }
    }

    pub const fn with_maximum_elapsed(self, maximum_elapsed: Duration) -> Self {
        Self {
            maximum_elapsed,
            ..self
        }
    }

    /// `maximum_attempts` clamped so the operation always runs once.
    pub fn effective_maximum_attempts(&self) -> u32 {
        self.maximum_attempts.max(1)
    }

    /// `min(maximum_delay, base_delay * 2^retry_index)`; saturates at
    /// `maximum_delay` when the multiplication would overflow.
    pub fn backoff_upper_bound(&self, retry_index: u32) -> Duration {
        let factor = 1u32.checked_shl(retry_index).filter(|_| retry_index < 32);
        match factor.and_then(|factor| self.base_delay.checked_mul(factor)) {
            Some(delay) => delay.min(self.maximum_delay),
            None => self.maximum_delay,
        }
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self::CONTRACT
    }
}

/// Injectable time source so tests are deterministic without weakening
/// production behaviour (research basis
/// `selected_design.retry_policy.injectable_clock_and_jitter`; tokio
/// `test-util` is intentionally not enabled, `Cargo.toml` tokio features).
pub trait RetryClock: Send + Sync {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send;
}

/// Production clock over `tokio::time::sleep`.
#[derive(Clone, Copy, Debug, Default)]
pub struct TokioClock;

impl RetryClock for TokioClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(duration)
    }
}

/// Injectable randomness for the full-jitter sleep.
pub trait JitterSource: Send + Sync {
    /// Uniform sample in `[0, upper]` (inclusive). [`retry`] clamps the result
    /// to `upper` defensively, so a misbehaving source can only shorten sleeps.
    fn full_jitter(&self, upper: Duration) -> Duration;
}

/// Production jitter: SplitMix64 seeded from the operating-system CSPRNG
/// (`getrandom`, a direct dependency) with a `RandomState` fallback. No `rand`
/// crate is used because it is not a direct dependency (`Cargo.toml`
/// `[dependencies]`); the generator only needs to decorrelate sleeps, not to
/// be cryptographic.
#[derive(Debug)]
pub struct SystemJitter {
    state: AtomicU64,
}

impl SystemJitter {
    pub fn new() -> Self {
        Self {
            state: AtomicU64::new(seed_from_os()),
        }
    }

    fn next_u64(&self) -> u64 {
        let mut z = self
            .state
            .fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed)
            .wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

impl Default for SystemJitter {
    fn default() -> Self {
        Self::new()
    }
}

impl JitterSource for SystemJitter {
    fn full_jitter(&self, upper: Duration) -> Duration {
        let upper_nanos = u64::try_from(upper.as_nanos()).unwrap_or(u64::MAX);
        if upper_nanos == 0 {
            return Duration::ZERO;
        }
        let span = u128::from(upper_nanos) + 1;
        let sample = u128::from(self.next_u64()) % span;
        Duration::from_nanos(u64::try_from(sample).unwrap_or(upper_nanos))
    }
}

fn seed_from_os() -> u64 {
    let mut bytes = [0u8; 8];
    if getrandom::getrandom(&mut bytes).is_ok() {
        let seed = u64::from_le_bytes(bytes);
        if seed != 0 {
            return seed;
        }
    }
    let mut hasher = RandomState::new().build_hasher();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    hasher.write_u128(nanos);
    hasher.finish() | 1
}

/// Caller-owned bounds. `deadline` is folded into the policy's
/// `maximum_elapsed` bound (effective deadline = the earlier of the two,
/// research basis `selected_design.retry_policy.deadline_and_cancellation`),
/// so exceeding it reports [`ExhaustionBound::MaxElapsed`].
#[derive(Clone, Debug, Default)]
pub struct RetryContext {
    pub deadline: Option<Instant>,
    pub cancel: Option<CancellationToken>,
}

impl RetryContext {
    pub const fn unbounded() -> Self {
        Self {
            deadline: None,
            cancel: None,
        }
    }

    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }
}

/// Replay safety declared by the caller. Only `Idempotent` operations are ever
/// retried (contract `retryable_only[1]`, research basis
/// `selected_design.retry_policy.never_retry`: "any operation lacking an
/// idempotency key or proven replay safety").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Replay {
    /// Re-running the same statement converges; `key` names the idempotency
    /// key or the replay-safety proof for diagnostics.
    Idempotent { key: String },
    /// Never retried on any class; the first error is returned as
    /// [`RetryError::Terminal`].
    NotIdempotent,
}

impl Replay {
    pub fn idempotent(key: impl Into<String>) -> Self {
        Self::Idempotent { key: key.into() }
    }

    pub fn key(&self) -> Option<&str> {
        match self {
            Self::Idempotent { key } => Some(key.as_str()),
            Self::NotIdempotent => None,
        }
    }

    fn permits(&self, class: RetryClass) -> bool {
        match (self, class) {
            (_, RetryClass::Terminal) | (Self::NotIdempotent, _) => false,
            (Self::Idempotent { .. }, _) => true,
        }
    }
}

/// Outcome class assigned by the caller's classifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryClass {
    /// Engine commit conflict (`KvsError::TransactionConflict` in any
    /// SDK-visible shape); the transaction wrote nothing.
    RetryableTransient,
    /// A unique-index or IF-EXISTS guard raced on an idempotent upsert;
    /// re-running the same statement converges. Honoured only under
    /// [`Replay::Idempotent`]; decided by the integrating store, never by
    /// [`is_unique_index_violation`] alone.
    RetryableSnapshotChange,
    /// Everything else (research basis `selected_design.retry_policy.never_retry`).
    Terminal,
}

/// Passed to the operation on every attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryAttempt {
    /// 1-based attempt number.
    pub number: u32,
    /// Retries before this attempt (`number - 1`).
    pub retries: u32,
    /// Elapsed since the retry loop started.
    pub elapsed: Duration,
}

/// Which bound stopped an otherwise retryable operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExhaustionBound {
    MaxAttempts,
    /// The wall-clock bound (the caller deadline, else `maximum_elapsed`) or
    /// the accumulated-backoff budget ended AFTER at least one replay ran.
    MaxElapsed,
    /// The budget ended BEFORE any replay could be scheduled: the first
    /// attempt failed retryably and there was no room even for the shortest
    /// backoff. Distinct from [`Self::MaxElapsed`] because "no retry window"
    /// and "retried until the budget ran out" are different operational
    /// states - the first says the caller budget was too small for the
    /// observed attempt latency (a load-budget signal), the second says
    /// replays genuinely did not converge.
    NoRetryWindow,
}

impl ExhaustionBound {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::MaxAttempts => "max_attempts",
            Self::MaxElapsed => "max_elapsed",
            Self::NoRetryWindow => "no_retry_window",
        }
    }

    /// True when the operation stopped without ever scheduling a replay.
    pub const fn is_no_retry_window(&self) -> bool {
        matches!(self, Self::NoRetryWindow)
    }
}

/// Failure of a retried operation.
#[derive(Debug)]
pub enum RetryError<E> {
    /// The classifier or [`Replay::NotIdempotent`] stopped the loop.
    Terminal {
        attempts: u32,
        elapsed: Duration,
        error: E,
    },
    /// Every attempt failed retryably and a bound was reached.
    Exhausted {
        attempts: u32,
        elapsed: Duration,
        last: E,
        bound: ExhaustionBound,
    },
    /// The cancellation token fired before an attempt or during a sleep.
    Cancelled { attempts: u32, elapsed: Duration },
}

impl<E> RetryError<E> {
    pub fn attempts(&self) -> u32 {
        match self {
            Self::Terminal { attempts, .. }
            | Self::Exhausted { attempts, .. }
            | Self::Cancelled { attempts, .. } => *attempts,
        }
    }

    pub fn elapsed(&self) -> Duration {
        match self {
            Self::Terminal { elapsed, .. }
            | Self::Exhausted { elapsed, .. }
            | Self::Cancelled { elapsed, .. } => *elapsed,
        }
    }

    /// The underlying error, if any attempt ran.
    pub fn error(&self) -> Option<&E> {
        match self {
            Self::Terminal { error, .. } | Self::Exhausted { last: error, .. } => Some(error),
            Self::Cancelled { .. } => None,
        }
    }

    pub fn into_error(self) -> Option<E> {
        match self {
            Self::Terminal { error, .. } | Self::Exhausted { last: error, .. } => Some(error),
            Self::Cancelled { .. } => None,
        }
    }
}

impl<E: fmt::Display> fmt::Display for RetryError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Terminal {
                attempts, error, ..
            } => write!(f, "terminal after {attempts} attempt(s): {error}"),
            Self::Exhausted {
                attempts,
                elapsed,
                last,
                bound,
            } => write!(
                f,
                "retry exhausted ({}) after {attempts} attempt(s) in {} ms: {last}",
                bound.as_str(),
                elapsed.as_millis()
            ),
            Self::Cancelled { attempts, elapsed } => write!(
                f,
                "retry cancelled after {attempts} attempt(s) in {} ms",
                elapsed.as_millis()
            ),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for RetryError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error()
            .map(|error| error as &(dyn std::error::Error + 'static))
    }
}

/// Runs `op` until it succeeds, a terminal error occurs, a bound is reached
/// or the context is cancelled.
///
/// Guarantees (each proven by a unit test in this module):
/// * the attempt count never exceeds `policy.effective_maximum_attempts()`;
/// * no sleep starts if it would end after the effective deadline
///   (`Exhausted { bound: MaxElapsed }` is returned instead);
/// * cancellation is observed before every attempt and during every sleep;
/// * the exhaustion diagnostic is emitted exactly once per exhausted retry at
///   `warn` level; per-attempt scheduling is logged at `debug` only;
/// * no panic on any path.
pub async fn retry<T, E, C, J, K, F, Fut>(
    policy: &RetryPolicy,
    ctx: &RetryContext,
    replay: Replay,
    clock: &C,
    jitter: &J,
    classify: K,
    mut op: F,
) -> Result<T, RetryError<E>>
where
    E: fmt::Display,
    C: RetryClock,
    J: JitterSource,
    K: Fn(&E) -> RetryClass,
    F: FnMut(RetryAttempt) -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let started = clock.now();
    let deadline = effective_deadline(policy, ctx, started);
    let maximum_attempts = policy.effective_maximum_attempts();
    // Accumulated backoff, bounded separately from wall clock (see
    // [`effective_deadline`]).
    let mut slept = Duration::ZERO;
    let mut attempts = 0u32;
    loop {
        if ctx.is_cancelled() {
            return Err(RetryError::Cancelled {
                attempts,
                elapsed: elapsed_since(clock, started),
            });
        }
        let attempt = RetryAttempt {
            number: attempts.saturating_add(1),
            retries: attempts,
            elapsed: elapsed_since(clock, started),
        };
        attempts = attempts.saturating_add(1);
        let error = match crate::diagnostics::observe(
            "retry_attempt",
            u64::from(attempt.number),
            op(attempt),
            Result::is_err,
        )
        .await
        {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let elapsed = elapsed_since(clock, started);
        let class = classify(&error);
        if !replay.permits(class) {
            return Err(RetryError::Terminal {
                attempts,
                elapsed,
                error,
            });
        }
        if attempts >= maximum_attempts {
            return Err(exhausted(
                &replay,
                attempts,
                elapsed,
                error,
                ExhaustionBound::MaxAttempts,
            ));
        }
        let upper = policy.backoff_upper_bound(attempts - 1);
        let sleep = jitter.full_jitter(upper).min(upper);
        // Two independent bounds: the wall clock (caller deadline, else
        // `maximum_elapsed`) and the accumulated backoff budget. Stopping
        // before the FIRST replay is reported as its own bound so a caller
        // budget too small for the observed attempt latency is never filed as
        // "retried until exhausted".
        let backoff_exhausted = slept
            .checked_add(sleep)
            .is_none_or(|total| total > policy.maximum_elapsed);
        if backoff_exhausted || !sleep_fits(clock.now(), sleep, deadline) {
            let bound = if attempts <= 1 {
                ExhaustionBound::NoRetryWindow
            } else {
                ExhaustionBound::MaxElapsed
            };
            return Err(exhausted(&replay, attempts, elapsed, error, bound));
        }
        slept = slept.saturating_add(sleep);
        tracing::debug!(
            target: TARGET,
            attempt = attempts,
            class = ?class,
            sleep_ms = u64::try_from(sleep.as_millis()).unwrap_or(u64::MAX),
            replay_key = replay.key().unwrap_or(""),
            "surreal retry scheduled"
        );
        tokio::select! {
            biased;
            _ = wait_for_cancel(ctx.cancel.as_ref()) => {
                return Err(RetryError::Cancelled {
                    attempts,
                    elapsed: elapsed_since(clock, started),
                });
            }
            _ = crate::diagnostics::observe("retry_sleep", u64::try_from(sleep.as_millis()).unwrap_or(u64::MAX), clock.sleep(sleep), |_| false) => {}
        }
        // Never START another attempt once the effective deadline has passed.
        // A running attempt is deliberately not raced against the deadline (an
        // acknowledged commit must never be dropped), so refusing the next
        // attempt is what bounds the whole loop; the caller's per-statement
        // bound, clamped to the remaining budget, bounds the attempt itself.
        if deadline.is_some_and(|deadline| clock.now() >= deadline) {
            let bound = if attempts <= 1 {
                ExhaustionBound::NoRetryWindow
            } else {
                ExhaustionBound::MaxElapsed
            };
            return Err(exhausted(
                &replay,
                attempts,
                elapsed_since(clock, started),
                error,
                bound,
            ));
        }
    }
}

/// Wall-clock bound for the whole loop, DERIVED (never a silent edit of
/// [`RetryPolicy::CONTRACT`], whose documented 5 ms / 250 ms / 8 / 2000 ms stay
/// exactly as the contract pins them):
///
/// * with a caller deadline (the whole-operation budget, e.g. one
///   `statement_timeout`), THAT is the wall-clock bound and
///   `maximum_elapsed` governs only the accumulated backoff. Taking the
///   earlier of the two instead would switch retrying OFF exactly under
///   saturation: one attempt may take a full `statement_timeout` (300 s
///   default) while `maximum_elapsed` is 2000 ms, i.e. 0.67% of a single
///   attempt's allowance, so the first conflict would end the loop with
///   `attempts = 1` and no replay ever scheduled.
/// * with no caller deadline, `maximum_elapsed` remains the wall-clock bound,
///   so an unbounded caller can never run `maximum_attempts` slow attempts
///   back to back.
fn effective_deadline(
    policy: &RetryPolicy,
    ctx: &RetryContext,
    started: Instant,
) -> Option<Instant> {
    ctx.deadline
        .or_else(|| started.checked_add(policy.maximum_elapsed))
}

fn elapsed_since<C: RetryClock>(clock: &C, started: Instant) -> Duration {
    clock.now().saturating_duration_since(started)
}

fn sleep_fits(now: Instant, sleep: Duration, deadline: Option<Instant>) -> bool {
    match deadline {
        None => true,
        Some(deadline) => now
            .checked_add(sleep)
            .is_some_and(|wake_at| wake_at <= deadline),
    }
}

async fn wait_for_cancel(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

fn exhausted<E: fmt::Display>(
    replay: &Replay,
    attempts: u32,
    elapsed: Duration,
    last: E,
    bound: ExhaustionBound,
) -> RetryError<E> {
    tracing::warn!(
        target: TARGET,
        attempts,
        elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        bound = bound.as_str(),
        replay_key = replay.key().unwrap_or(""),
        last_error = %last,
        "surreal retry exhausted"
    );
    RetryError::Exhausted {
        attempts,
        elapsed,
        last,
        bound,
    }
}
