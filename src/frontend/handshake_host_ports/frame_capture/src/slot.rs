//! The one pending capture of a host and its asynchronous settlement.

use std::collections::VecDeque;
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::record::sha256_hex;
use crate::{screenshot_from_png, CaptureRecord, RawFrame, Region, ScreenshotError, ScreenshotResult};

/// How long a worker waits for the UI thread; the server's own boundary is the same two seconds.
pub const CAPTURE_DEADLINE: Duration = Duration::from_secs(2);
/// The capture records a slot keeps.
pub const MAX_RECORDS: usize = 16;

type Reply = SyncSender<Result<RawFrame, String>>;
type Waker = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    /// The order the UI thread has not taken yet.
    order: Option<(String, Reply)>,
    busy: bool,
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
    reply: Reply,
}

impl CaptureOrder {
    pub fn window_id(&self) -> &str {
        &self.window_id
    }

    /// Never blocks.
    pub fn settle(self, frame: Result<RawFrame, String>) {
        let _ = self.reply.try_send(frame);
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
        self.lock().order.take().map(|(window_id, reply)| CaptureOrder { window_id, reply })
    }

    /// The records of the last captures, oldest first.
    pub fn records(&self) -> Vec<CaptureRecord> {
        self.lock().records.iter().cloned().collect()
    }

    /// Drop the queued order and the records (account revocation, window privacy change).
    pub fn clear(&self) {
        let mut state = self.lock();
        state.order = None;
        state.records.clear();
    }

    /// Worker thread only: waits for the UI thread. No lock is held while waiting.
    pub fn capture(&self, window_id: &str) -> Result<ScreenshotResult, ScreenshotError> {
        let (reply, answer) = sync_channel(1);
        let waker = {
            let mut state = self.lock();
            if state.busy {
                return Err(ScreenshotError("a capture is already in progress".to_owned()));
            }
            state.busy = true;
            state.order = Some((window_id.to_owned(), reply));
            state.waker.clone()
        };
        if let Some(waker) = waker {
            waker();
        }
        let answered = answer.recv_timeout(CAPTURE_DEADLINE);
        {
            let mut state = self.lock();
            state.busy = false;
            state.order = None;
        }
        let frame = match answered {
            Ok(Ok(frame)) => frame,
            Ok(Err(reason)) => return Err(ScreenshotError(reason)),
            Err(RecvTimeoutError::Timeout) => {
                return Err(ScreenshotError("no presented frame arrived in time".to_owned()));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(ScreenshotError("the capture was withdrawn".to_owned()));
            }
        };
        let png = frame.to_png()?;
        let result = screenshot_from_png(&png, frame.width, frame.height);
        let record = CaptureRecord {
            window_id: window_id.to_owned(),
            renderer: frame.renderer,
            revision: frame.revision,
            region: Region { x: 0, y: 0, width: frame.width, height: frame.height },
            content_sha256: sha256_hex(&png),
            captured_at_utc: result.captured_at_utc.clone(),
        };
        let mut state = self.lock();
        if state.records.len() == MAX_RECORDS {
            state.records.pop_front();
        }
        state.records.push_back(record);
        Ok(result)
    }
}
