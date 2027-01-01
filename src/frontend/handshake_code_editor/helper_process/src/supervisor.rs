use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::running::lock;
use crate::{EndReason, FolderTrust, Helper, Limits, Messages, Program, StartError};

/// How often a program that crashes is started again.
#[derive(Debug, Clone)]
pub struct RestartPolicy {
    /// This many crashes...
    pub crashes: usize,
    /// ...within this time, and it is not started any more.
    pub within: Duration,
    /// The pause after the first crash. It doubles with every further one.
    pub first_pause: Duration,
    pub longest_pause: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            crashes: 5,
            within: Duration::from_secs(180),
            first_pause: Duration::from_secs(1),
            longest_pause: Duration::from_secs(30),
        }
    }
}

#[derive(Default)]
struct Crashes {
    times: VecDeque<Instant>,
    given_up: bool,
    stderr: String,
}

/// Starts one program again and again, but not without end.
pub struct Supervisor {
    program: Program,
    limits: Limits,
    policy: RestartPolicy,
    trust: Arc<dyn FolderTrust>,
    crashes: Arc<Mutex<Crashes>>,
}

impl Supervisor {
    pub fn new(program: Program, limits: Limits, policy: RestartPolicy, trust: Arc<dyn FolderTrust>) -> Self {
        Self { program, limits, policy, trust, crashes: Arc::default() }
    }

    pub fn program(&self) -> &Program {
        &self.program
    }

    /// Starts it, unless it crashed a moment ago or too often. Every end that nobody asked for counts as a crash.
    pub fn start(&self) -> Result<(Helper, Messages), StartError> {
        self.may_start()?;
        let (crashes, policy) = (Arc::clone(&self.crashes), self.policy.clone());
        let started = Helper::start_watched(&self.program, &self.limits, &*self.trust, move |end| {
            if end.reason != EndReason::Asked {
                lock(&crashes).add(&policy, end.stderr.clone());
            }
        });
        if let Err(StartError::Io(error)) = &started {
            lock(&self.crashes).add(&self.policy, error.to_string());
        }
        started
    }

    /// Whether `start` would be tried now.
    pub fn may_start(&self) -> Result<(), StartError> {
        let crashes = lock(&self.crashes);
        if crashes.given_up {
            return Err(StartError::TooManyCrashes { stderr: crashes.stderr.clone() });
        }
        let Some(last) = crashes.times.back() else {
            return Ok(());
        };
        let doubled = 2u32.saturating_pow(crashes.times.len() as u32 - 1);
        let pause = self.policy.first_pause.saturating_mul(doubled).min(self.policy.longest_pause);
        match pause.checked_sub(last.elapsed()) {
            Some(rest) if !rest.is_zero() => Err(StartError::Waiting(rest)),
            _ => Ok(()),
        }
    }

    /// A person asked to try again: the crashes until now no longer count.
    pub fn allow_again(&self) {
        *lock(&self.crashes) = Crashes::default();
    }
}

impl Crashes {
    fn add(&mut self, policy: &RestartPolicy, stderr: String) {
        let now = Instant::now();
        self.times.retain(|time| now.duration_since(*time) < policy.within);
        self.times.push_back(now);
        self.given_up = self.times.len() >= policy.crashes;
        self.stderr = stderr;
    }
}
