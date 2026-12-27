//! Ordered observations for a partial replacement and the fallback move.

use std::time::{Duration, Instant};

pub enum Observation<E> {
    Expected(bool),
    Original(bool),
    BackupOriginal(bool),
    TargetAbsent(bool),
    Restored { result: Result<(), E>, original: bool },
    AfterTempSync { error: E, original: bool },
}

pub enum Recovery<E> {
    Accept,
    CheckOriginal,
    CheckBackup,
    CheckAbsent,
    Restore,
    SyncTempAndRecheck,
    OriginalUsable,
    OriginalRestored,
    OriginalVerifiedAfterSync(E),
    RestoredDespiteError(E),
    Ambiguous(E),
    RestoreFailed(E),
    Unresolved,
}

pub fn recover<E>(observation: Observation<E>) -> Recovery<E> {
    use Observation::*;
    use Recovery::*;
    match observation {
        Expected(true) => Accept,
        Expected(false) => CheckOriginal,
        Original(true) => OriginalUsable,
        Original(false) => CheckBackup,
        BackupOriginal(false) | TargetAbsent(false) => Unresolved,
        BackupOriginal(true) => CheckAbsent,
        TargetAbsent(true) => Restore,
        Restored { result: Ok(()), original: true } => OriginalRestored,
        Restored { result: Ok(()), original: false } => SyncTempAndRecheck,
        Restored { result: Err(error), original: true } => RestoredDespiteError(error),
        Restored { result: Err(error), original: false } => RestoreFailed(error),
        AfterTempSync { error, original: true } => OriginalVerifiedAfterSync(error),
        AfterTempSync { error, original: false } => Ambiguous(error),
    }
}

pub enum Attempt<E> {
    Compared(Result<bool, String>),
    MoveFailed { error: E, sharing_denied: bool },
}

pub enum Effect<E> {
    Move,
    Changed,
    Unreadable(String),
    Failed(E),
    RecheckAfter(Duration),
}

/// The deadline limits waiting, never the first move or a successful comparison.
pub fn update<E>(
    now: impl FnOnce() -> Instant,
    deadline: Instant,
    attempt: &mut u64,
    input: Attempt<E>,
) -> Effect<E> {
    match input {
        Attempt::Compared(Ok(true)) => return Effect::Move,
        Attempt::Compared(Ok(false)) => return Effect::Changed,
        Attempt::Compared(Err(why)) => {
            if now() >= deadline {
                return Effect::Unreadable(why);
            }
        }
        Attempt::MoveFailed { error, sharing_denied } => {
            if !sharing_denied || now() >= deadline {
                return Effect::Failed(error);
            }
        }
    }
    *attempt = attempt.wrapping_add(1);
    Effect::RecheckAfter(Duration::from_millis(1 + *attempt % 7))
}
