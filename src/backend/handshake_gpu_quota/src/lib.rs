//! How much graphics memory Handshake may use on an installation, and who holds it (MT-278, GPU-QUOTA-001 to 018).
//!
//! # How a host uses it
//!
//! 1. Run [`SCHEMA`] with the database's system login, then replace `fn::gpu_quota_right($policy, $action)` by the
//!    host's own answer for the signed-in person. Without that nobody may read or change the limit.
//! 2. The owner's session calls [`register`] once, with [`Limits::proposed`] or the owner's own number, and later
//!    [`read`] and [`configure`].
//! 3. The one process that holds the database opens a [`Ledger`]. Every other Handshake process asks through it: each
//!    request names the process it is for.
//! 4. Each piece of graphics work: [`Ledger::admit`], then [`Ledger::in_use`], then [`Ledger::settle`] once.
//!
//! # When it refuses
//!
//! | Answer | Meaning | What to do |
//! | --- | --- | --- |
//! | [`QuotaError::HostQuotaUnavailable`] | no policy, no right, or the ledger could not decide | sign in as the owner and set the limit; the log has a failed decision |
//! | [`QuotaError::NotEnough`] | the limit would be passed; it says by how much and who holds the memory | close that work, or raise the limit |
//! | [`QuotaError::DeviceFull`] | the driver reports less free memory than asked | close other programs |
//! | [`QuotaError::TooManyClaims`] | too many pieces of work hold memory | wait for one to end |
//! | [`QuotaError::UnknownProcess`] | the process named is not running | none: the request is wrong or late |
//! | [`QuotaError::Settled`] | the claim ended before | none: it is counted once |
//!
//! A claim holds no content, prompts, file names or paths, and no person can read claims: only the totals.

mod ledger;
mod policy;
mod process;

use std::fmt;
use std::future::Future;
use std::time::Duration;

use surrealdb::types::QueryError;
use uuid::Uuid;

pub use ledger::Ledger;
pub use policy::{configure, read, register, Limits, PolicyView, WINDOW_SHARE_BYTES};

/// The tables, rules and functions. The host runs it with its system login; running it again changes no data.
pub const SCHEMA: &str = include_str!("schema.surql");

/// One process: its number and its start time, in 100 ns since 1601, as the operating system gives them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Process {
    pub id: u32,
    pub birth_100ns: u64,
}

/// A request for graphics memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimRequest {
    /// The operation the memory is for. It has one claim, and only it can settle that claim.
    pub operation: Uuid,
    /// The registered name of the module: lower-case letters, digits, `_`, `.`, `-`, at most 64.
    pub module: String,
    pub client: u64,
    /// The application window itself, under `device.gpu.shell`. The host sets this, never the client.
    pub for_shell: bool,
    /// An opaque identity of the account the work is for; none for the window.
    pub account: Option<String>,
    /// An opaque reference to the original authorization.
    pub provenance: [u8; 32],
    /// The stable identity of the device; it must be the policy's.
    pub device: String,
    pub device_generation: u64,
    /// The process that will hold the memory. The host takes it from the connection, never from the client's word.
    pub process: Process,
    /// Another process may hold the memory too, so the end of this one does not free it.
    pub shared: bool,
    pub bytes: u64,
    /// What the driver reports as free right now, when it reports it.
    pub device_free_bytes: Option<u64>,
}

/// An admitted claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Admitted {
    pub claim: Uuid,
    pub operation: Uuid,
    /// The revision of the limit it was admitted under; 0 for the start allowance.
    pub policy_revision: u64,
    pub bytes: u64,
    pub max_in_flight: u32,
}

/// How the work under a claim ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Canceled,
    Failed,
    DeviceLost,
    /// The work never reached the device.
    NoEffect,
    /// Cancelled, timed out or lost from sight: all of the memory is kept back.
    Unknown,
}

impl Outcome {
    const fn key(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Canceled => "canceled",
            Self::Failed => "failed",
            Self::DeviceLost => "device_lost",
            Self::NoEffect => "no_effect",
            Self::Unknown => "unknown",
        }
    }
}

/// What a module holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    pub module: String,
    pub bytes: u64,
}

/// Why nothing was done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuotaError {
    /// No valid policy, limit or right. Never an unlimited amount.
    HostQuotaUnavailable,
    /// The limit would be passed by `missing_bytes`. `holders` names the window and the modules of the same account;
    /// what other accounts hold is only `others_bytes`.
    NotEnough { missing_bytes: u64, holders: Vec<Holder>, others_bytes: u64 },
    DeviceFull,
    TooManyClaims,
    UnknownProcess,
    /// The claim is not this operation's.
    NotYours,
    /// The claim was settled before.
    Settled,
    MoreThanClaimed,
    /// A number outside its bounds.
    InvalidLimit,
    /// The policy was changed in the meantime; it is at this revision now.
    Changed { revision: u64 },
    /// The database failed.
    Store(String),
}

impl fmt::Display for QuotaError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HostQuotaUnavailable => out.write_str("no graphics memory limit applies to this request, so it is refused"),
            Self::NotEnough { missing_bytes, holders, others_bytes } => {
                write!(out, "{missing_bytes} bytes of graphics memory are missing; held by")?;
                for holder in holders {
                    write!(out, " {}: {};", holder.module, holder.bytes)?;
                }
                write!(out, " others: {others_bytes}")
            }
            Self::DeviceFull => out.write_str("the graphics device has less free memory than this work needs"),
            Self::TooManyClaims => out.write_str("too much graphics work holds memory at once"),
            Self::UnknownProcess => out.write_str("the process named in the request is not running"),
            Self::NotYours => out.write_str("the claim belongs to another operation"),
            Self::Settled => out.write_str("the claim is settled already"),
            Self::MoreThanClaimed => out.write_str("more graphics memory than the claim holds"),
            Self::InvalidLimit => out.write_str("the number is outside its bounds"),
            Self::Changed { revision } => write!(out, "the limit was changed; it is at revision {revision} now"),
            Self::Store(error) => write!(out, "the graphics memory ledger failed: {error}"),
        }
    }
}

impl std::error::Error for QuotaError {}

impl From<surrealdb::Error> for QuotaError {
    fn from(error: surrealdb::Error) -> Self {
        Self::Store(error.to_string())
    }
}

/// Run a transaction again when another one got in first. That one has finished then, so somebody always gets on.
async fn again_on_conflict<T, F>(mut run: impl FnMut() -> F) -> Result<T, QuotaError>
where
    F: Future<Output = Result<T, surrealdb::Error>>,
{
    let mut attempt: u32 = 0;
    loop {
        match run().await {
            Err(error) if attempt < 50 && is_conflict(&error) => {
                attempt += 1;
                // Uneven waits, so that two do not meet again and again.
                let spread = u64::from(Uuid::now_v7().as_bytes()[15]) % 8;
                tokio::time::sleep(Duration::from_millis(u64::from(attempt.min(10)) + spread)).await;
            }
            done => return done.map_err(QuotaError::from),
        }
    }
}

fn is_conflict(error: &surrealdb::Error) -> bool {
    matches!(error.query_details(), Some(QueryError::TransactionConflict))
        || error.message().contains("Transaction conflict")
}

fn signed(value: u64) -> Result<i64, QuotaError> {
    i64::try_from(value).map_err(|_| QuotaError::InvalidLimit)
}

fn unsigned(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}
