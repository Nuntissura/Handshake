//! When a wake is posted, and when it is posted again. Decisions only; `platform::wake` carries them out.
//!
//! A wake that was accepted is dispatched, unless it is cancelled, replaced or the loop ends. Posting it can fail (a
//! full message queue), and a posted message can be taken out and thrown away by somebody else's loop. So every post
//! carries a number. A dispatch settles its own post and every earlier one, because the posted messages of one queue
//! come out in order. A post that no dispatch settled is posted again, after an interval that doubles with each post
//! nobody answered, up to [`REPEAT_MAX`], for as long as the wake is wanted (MT-214 W2, MT-215 F1).
//!
//! Bounded (MT-214 R2-N3, E3-F4, MT-215 F4). A refused post is tried again after [`RETRY`], doubled for each refusal in
//! a row up to [`REPEAT_MAX`]. After [`BLIND_POSTS`] posts nobody answered, the next one waits for a sign that the loop
//! takes posts out of its queue: a dispatched wake of any lane, or a probe it answered while no wake post waited
//! (`platform::wake::Pulse`). A loop that takes nothing out, because it hangs or waits in a SendMessage to another
//! thread, keeps the posts it has in its queue, so more would only fill it; it holds at most [`BLIND_POSTS`] per lane.
//! One that runs and threw them away gets the next post as soon as it answers.

use std::time::Duration;

/// How long after a refused post the next one follows, the first time.
pub(crate) const RETRY: Duration = Duration::from_millis(10);

/// How many posts may go unanswered before the next one waits for a sign that the loop runs.
pub(crate) const BLIND_POSTS: u32 = 4;

/// How long a post may go unanswered before it is posted again.
pub(crate) const REPEAT: Duration = Duration::from_millis(500);

/// The longest interval between posts nobody answered.
pub(crate) const REPEAT_MAX: Duration = Duration::from_secs(8);

/// How long a lane waits after a dispatch while the Operator's input waits in the queue, so a lane that asks again at
/// once does not keep input out: a posted message comes out before input.
pub(crate) const YIELD: Duration = Duration::from_millis(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Armed {
    value: u64,
    due: u64,
}

/// What to do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Nothing is wanted: no timer.
    Idle,
    /// Look again at this time.
    LookAt(u64),
    /// Post now, with this number, then report with [`WakeSlot::posted`].
    Post(u64),
    /// Ask the loop whether it runs, and look again at this time, or when it answers.
    Ask(u64),
}

/// A wake that the loop dispatched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Taken {
    pub(crate) value: u64,
    /// How long after it was due.
    pub(crate) late: u64,
}

/// One wake at a time: the newest.
#[derive(Debug, Default)]
pub(crate) struct WakeSlot {
    armed: Option<Armed>,
    /// The number of the newest post the queue took.
    posted: u64,
    /// Every post up to this number was dispatched, or thrown away in front of one that was.
    settled: u64,
    /// When the newest post was taken.
    posted_at: u64,
    /// Posts taken since the last dispatch.
    unanswered: u32,
    /// No post before this time.
    not_before: u64,
    /// Posts refused in a row.
    refused: u32,
    /// No post before this time, after a refused one.
    retry_at: u64,
    /// What the newest post changed, for [`WakeSlot::unposted`].
    undo: Undo,
}

/// The fields a post overwrites, as they were before it.
#[derive(Clone, Copy, Debug, Default)]
struct Undo {
    posted_at: u64,
    unanswered: u32,
    refused: u32,
    retry_at: u64,
}

impl WakeSlot {

    /// Arm a wake due at `due`, in place of one that has not been dispatched. Decides nothing: the caller steps.
    pub(crate) fn arm_at(&mut self, value: u64, due: u64) {
        self.armed = Some(Armed { value, due });
    }

    /// What is needed at this time. `life` is when the loop last showed that it runs; 0 for never.
    pub(crate) fn step(&self, now: u64, life: u64) -> Step {
        let Some(armed) = self.armed else {
            return Step::Idle;
        };
        let start = armed.due.max(self.not_before).max(self.retry_at);
        if now < start {
            return Step::LookAt(start);
        }
        if self.settled == self.posted {
            return Step::Post(self.next_number());
        }
        let repeat_at = self.posted_at.saturating_add(self.interval());
        if now < repeat_at {
            Step::LookAt(repeat_at)
        } else if self.unanswered < BLIND_POSTS || life > self.posted_at {
            Step::Post(self.next_number())
        } else {
            Step::Ask(now.saturating_add(nanos(REPEAT_MAX)))
        }
    }

    /// The outcome of the post with this number. Returns when to look again.
    pub(crate) fn posted(&mut self, now: u64, number: u64, taken: bool) -> u64 {
        if !taken {
            let wait = nanos(RETRY)
                .saturating_mul(1 << self.refused.min(16))
                .min(nanos(REPEAT_MAX));
            self.refused = self.refused.saturating_add(1);
            self.retry_at = now.saturating_add(wait);
            return self.retry_at;
        }
        self.undo = Undo {
            posted_at: self.posted_at,
            unanswered: self.unanswered,
            refused: self.refused,
            retry_at: self.retry_at,
        };
        self.refused = 0;
        self.retry_at = 0;
        self.posted = self.posted.max(number);
        self.posted_at = now;
        self.unanswered = self.unanswered.saturating_add(1);
        now.saturating_add(self.interval())
    }

    /// The post with this number, counted as taken before it was made (so that no second thread decides on the same
    /// number while the first is posting it outside the lock), was refused by the queue after all: undo the count and
    /// count the refusal. Returns when to look again.
    pub(crate) fn unposted(&mut self, now: u64, number: u64) -> u64 {
        if self.posted == number {
            self.posted = number.saturating_sub(1);
            self.posted_at = self.undo.posted_at;
            self.unanswered = self.undo.unanswered;
            self.refused = self.undo.refused;
            self.retry_at = self.undo.retry_at;
        } else {
            // A later post was counted since; only this one is not in the queue.
            self.unanswered = self.unanswered.saturating_sub(1);
        }
        self.posted(now, number, false)
    }

    /// The loop dispatched the post with this number. Returns the wake, if one is due. A number that is not one of an
    /// open post (forged, replayed, or settled before) changes nothing. While `input_waits`, no post follows for
    /// [`YIELD`].
    pub(crate) fn dispatched(&mut self, now: u64, number: u64, input_waits: bool) -> Option<Taken> {
        if number <= self.settled || number > self.posted {
            return None;
        }
        self.settled = number;
        self.unanswered = 0;
        self.not_before = if input_waits {
            now.saturating_add(nanos(YIELD))
        } else {
            0
        };
        let armed = self.armed.filter(|armed| now >= armed.due)?;
        self.armed = None;
        Some(Taken {
            value: armed.value,
            late: now.saturating_sub(armed.due),
        })
    }

    /// Withdraw the wake. A post that is under way then dispatches nothing.
    pub(crate) fn cancel(&mut self) {
        self.armed = None;
    }

    fn next_number(&self) -> u64 {
        self.posted.wrapping_add(1).max(1)
    }

    /// How long the newest post may go unanswered: [`REPEAT`], doubled for each further post nobody answered.
    fn interval(&self) -> u64 {
        let doublings = self.unanswered.saturating_sub(1).min(16);
        nanos(REPEAT)
            .saturating_mul(1 << doublings)
            .min(nanos(REPEAT_MAX))
    }
}

/// Whole nanoseconds, as far as they fit.
pub(crate) fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}
