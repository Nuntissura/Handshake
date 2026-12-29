//! The one pending capture of a host and its asynchronous settlement.

use std::collections::VecDeque;
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use crate::{screenshot_from_png, CaptureAttribution, CaptureRecord, RawFrame, Region, ScreenshotError, ScreenshotResult, MAX_FRAME_BYTES};

/// How long a worker waits for the UI thread; the server's own boundary is the same two seconds.
pub const CAPTURE_DEADLINE: Duration = Duration::from_secs(2);
/// The capture records a slot keeps.
pub const MAX_RECORDS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureFailure {
    Busy,
    WindowUnavailable,
    UnsupportedFormat,
    Unavailable,
    Readback(&'static str),
    Revoked,
    TimedOut,
    TooLarge,
    Image(ScreenshotError),
}

impl From<CaptureFailure> for ScreenshotError {
    fn from(failure: CaptureFailure) -> Self {
        Self(match failure {
            CaptureFailure::Busy => "a capture is already in progress",
            CaptureFailure::WindowUnavailable => "the window is unavailable",
            CaptureFailure::UnsupportedFormat => "unsupported capture format",
            CaptureFailure::Unavailable => "no presented frame is available",
            CaptureFailure::Readback(code) => code,
            CaptureFailure::Revoked => "the capture was withdrawn",
            CaptureFailure::TimedOut => "no presented frame arrived in time",
            CaptureFailure::TooLarge => "captured frame size is outside the capture limit",
            CaptureFailure::Image(error) => return error,
        }.to_owned())
    }
}

type Reply = SyncSender<Result<RawFrame, CaptureFailure>>;
type Waker = Arc<dyn Fn() + Send + Sync>;

struct Active {
    window_id: String,
    /// Only the queued or taken order keeps the channel open. Dropping it wakes the worker.
    reply: Weak<Reply>,
    revoked: bool,
}

#[derive(Default)]
struct State {
    order: Option<CaptureOrder>,
    closed: bool,
    active: Option<Active>,
    records: VecDeque<CaptureRecord>,
    waker: Option<Waker>,
}

/// Shared by the workers that ask for captures and the UI thread that answers them. At most one capture runs.
#[derive(Clone, Default)]
pub struct CaptureSlot {
    state: Arc<Mutex<State>>,
}

/// One capture the UI thread has to answer. Dropping it unanswered fails the capture.
pub struct CaptureOrder {
    window_id: String,
    reply: Arc<Reply>,
}

impl CaptureOrder {
    pub fn window_id(&self) -> &str {
        &self.window_id
    }

    /// Never blocks.
    pub fn settle(self, frame: Result<RawFrame, String>) {
        self.finish(frame.map_err(|reason| CaptureFailure::Image(ScreenshotError(reason))));
    }

    pub(crate) fn finish(self, frame: Result<RawFrame, CaptureFailure>) {
        let _ = self.reply.try_send(frame);
    }
}

/// Keep the admission through PNG encoding and publication. Release it on every worker exit.
struct Admission<'a>(&'a CaptureSlot);

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.order = None;
        state.active = None;
    }
}

impl CaptureSlot {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Called from any thread after an order was queued, so a UI that only draws on demand wakes.
    pub fn set_waker(&self, waker: Arc<dyn Fn() + Send + Sync>) {
        self.lock().waker = Some(waker);
    }

    /// UI thread: the queued order, if any. Never blocks on a capture.
    pub fn take_order(&self) -> Option<CaptureOrder> {
        self.lock().order.take()
    }

    /// The records of the last captures, oldest first.
    pub fn records(&self) -> Vec<CaptureRecord> {
        self.lock().records.iter().cloned().collect()
    }

    /// Revoke queued, in-flight and encoding work, and forget the records.
    pub fn clear(&self) {
        self.withdraw(None);
    }

    /// A worker admitted under an old server token can never submit another capture.
    pub fn close(&self) {
        self.lock().closed = true;
        self.clear();
    }

    pub fn forget_window(&self, window_id: &str) {
        self.withdraw(Some(window_id));
    }

    fn withdraw(&self, window_id: Option<&str>) {
        let mut state = self.lock();
        state.records.retain(|record| window_id.is_some_and(|id| id != record.window_id));
        if let Some(active) = &mut state.active {
            if window_id.is_none_or(|id| id == active.window_id) {
                active.revoked = true;
                if let Some(reply) = active.reply.upgrade() {
                    let _ = reply.try_send(Err(CaptureFailure::Revoked));
                }
                state.order = None;
            }
        }
    }

    /// Worker thread only: waits for the UI thread. No lock is held while waiting.
    pub fn capture(&self, window_id: &str) -> Result<ScreenshotResult, ScreenshotError> {
        self.try_capture(window_id).map_err(Into::into)
    }

    pub fn try_capture(&self, window_id: &str) -> Result<ScreenshotResult, CaptureFailure> {
        self.capture_inner(window_id, None)
    }

    pub fn capture_attributed(
        &self, window_id: &str, attribution: CaptureAttribution,
    ) -> Result<ScreenshotResult, ScreenshotError> {
        self.capture_inner(window_id, Some(attribution)).map_err(Into::into)
    }

    fn capture_inner(
        &self, window_id: &str, attribution: Option<CaptureAttribution>,
    ) -> Result<ScreenshotResult, CaptureFailure> {
        let deadline = Instant::now() + CAPTURE_DEADLINE;
        let (reply, answer) = sync_channel(1);
        let reply = Arc::new(reply);
        let waker = {
            let mut state = self.lock();
            if state.closed {
                return Err(CaptureFailure::Revoked);
            }
            if state.active.is_some() {
                return Err(CaptureFailure::Busy);
            }
            state.active = Some(Active {
                window_id: window_id.to_owned(),
                reply: Arc::downgrade(&reply),
                revoked: false,
            });
            state.order = Some(CaptureOrder { window_id: window_id.to_owned(), reply });
            state.waker.clone()
        };
        let _admission = Admission(self);
        if let Some(waker) = waker {
            waker();
        }
        let frame = answer.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|error| match error {
                RecvTimeoutError::Timeout => CaptureFailure::TimedOut,
                RecvTimeoutError::Disconnected => CaptureFailure::Revoked,
            })??;
        if frame.texels.len() > MAX_FRAME_BYTES {
            return Err(CaptureFailure::TooLarge);
        }
        let png = frame.to_png().map_err(CaptureFailure::Image)?;
        let result = screenshot_from_png(&png, frame.width, frame.height);
        let record = CaptureRecord {
            window_id: window_id.to_owned(),
            attribution,
            renderer: frame.renderer,
            revision: frame.revision,
            region: Region { x: 0, y: 0, width: frame.width, height: frame.height },
            content_sha256: result.sha256.clone(),
            captured_at_utc: result.captured_at_utc.clone(),
        };
        let mut state = self.lock();
        if state.active.as_ref().is_none_or(|active| active.revoked) {
            return Err(CaptureFailure::Revoked);
        }
        if Instant::now() >= deadline {
            return Err(CaptureFailure::TimedOut);
        }
        if state.records.len() == MAX_RECORDS {
            state.records.pop_front();
        }
        state.records.push_back(record);
        Ok(result)
    }
}
