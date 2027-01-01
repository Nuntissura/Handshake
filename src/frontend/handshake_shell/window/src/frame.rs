//! Which frames a window wants, and what became of them.
//!
//! Nothing is drawn unless something asked for it. A frame that is asked for and not presented is the sign of a loop
//! that lives and shows nothing: [`FrameProgress::waiting`] measures it, because a heartbeat cannot (MT-215 HB-4).

use std::time::Duration;

/// Names one due frame of one window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FrameTicket(pub(crate) u64);

/// Why a frame is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameCause {
    /// The host asked for it.
    Requested,
    /// The operating system needs the window drawn: shown, uncovered or resized.
    Exposed,
}

/// What became of a due frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameOutcome {
    /// It was handed to presentation.
    Presented,
    /// Nothing had to change on screen.
    Unchanged,
    /// It could not be drawn or presented. It is still wanted: ask again when that has changed.
    Failed,
}

/// Frames of one window so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameProgress {
    /// Frames handed to the host.
    pub due: u64,
    /// Frames presented.
    pub presented: u64,
    /// Frames that were not presented because of a failure.
    pub failed: u64,
    /// How long a wanted frame has been waiting to be presented. `None` when none is wanted, and while the window
    /// cannot show one (hidden, minimised or empty).
    pub waiting: Option<Duration>,
}

/// The frames of one window.
#[derive(Debug, Default)]
pub(crate) struct FrameLedger {
    next: u64,
    /// Since when a frame is wanted and not presented.
    wanted_since: Option<u64>,
    /// The host asked for a frame since the last one became due.
    requested: bool,
    /// The frame the host has not answered yet.
    outstanding: Option<FrameTicket>,
    /// Since when another frame is wanted while one is outstanding.
    again_since: Option<u64>,
    due: u64,
    presented: u64,
    failed: u64,
}

impl FrameLedger {
    /// The host asks for a frame. Returns whether the operating system has to be asked for a paint now; when one is
    /// outstanding, that happens once it is answered.
    pub(crate) fn request(&mut self, now: u64) -> bool {
        self.requested = true;
        self.wanted_since.get_or_insert(now);
        if self.outstanding.is_some() {
            self.again_since.get_or_insert(now);
            return false;
        }
        true
    }

    /// The operating system lets the window paint. Returns the frame to hand to the host, if one is due.
    pub(crate) fn paint(&mut self, now: u64) -> Option<(FrameTicket, FrameCause)> {
        self.wanted_since.get_or_insert(now);
        if self.outstanding.is_some() {
            self.again_since.get_or_insert(now);
            return None;
        }
        let cause = if std::mem::take(&mut self.requested) {
            FrameCause::Requested
        } else {
            FrameCause::Exposed
        };
        self.next = self.next.wrapping_add(1);
        self.due = self.due.saturating_add(1);
        let ticket = FrameTicket(self.next);
        self.outstanding = Some(ticket);
        Some((ticket, cause))
    }

    /// The host says what became of a frame. Returns whether another paint is needed; `None` when it names a frame
    /// that is not outstanding.
    pub(crate) fn answer(&mut self, ticket: FrameTicket, outcome: FrameOutcome) -> Option<bool> {
        if self.outstanding != Some(ticket) {
            return None;
        }
        self.outstanding = None;
        match outcome {
            FrameOutcome::Presented => self.presented = self.presented.saturating_add(1),
            FrameOutcome::Unchanged => {}
            FrameOutcome::Failed => self.failed = self.failed.saturating_add(1),
        }
        let again_since = self.again_since.take();
        if outcome != FrameOutcome::Failed {
            self.wanted_since = again_since;
        }
        Some(again_since.is_some())
    }

    /// A frame is wanted and nothing is on its way to the host.
    pub(crate) fn wants_paint(&self) -> bool {
        self.wanted_since.is_some() && self.outstanding.is_none()
    }

    pub(crate) fn progress(&self, now: u64, can_show: bool) -> FrameProgress {
        FrameProgress {
            due: self.due,
            presented: self.presented,
            failed: self.failed,
            waiting: self
                .wanted_since
                .filter(|_| can_show)
                .map(|since| Duration::from_nanos(now.saturating_sub(since))),
        }
    }
}
