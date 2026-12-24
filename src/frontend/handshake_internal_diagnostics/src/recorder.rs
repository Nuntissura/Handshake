use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use handshake_diag_ring::DiagEvent;

/// Capacity of the bounded last-N buffer the in-process Diagnostics Panel reads.
pub const BUFFER_CAP: usize = 512;

struct RecorderState {
    events: VecDeque<DiagEvent>,
    next_observation_sequence: u64,
}

/// Bounded typed storage with one guard for both recording paths.
pub struct TypedRecorder {
    state: Mutex<RecorderState>,
    dropped: AtomicU64,
}

/// Keeps both event paths serialized until the host finishes publication.
#[must_use = "the recording lock is released when the guard is dropped"]
pub struct RecordingGuard<'a> {
    state: MutexGuard<'a, RecorderState>,
    dropped: &'a AtomicU64,
}

impl Default for TypedRecorder {
    fn default() -> Self {
        Self {
            state: Mutex::new(RecorderState {
                events: VecDeque::with_capacity(BUFFER_CAP),
                next_observation_sequence: 1,
            }),
            dropped: AtomicU64::new(0),
        }
    }
}

impl TypedRecorder {
    pub fn lock_recording(&self) -> RecordingGuard<'_> {
        RecordingGuard {
            state: self.state.lock().unwrap_or_else(|error| error.into_inner()),
            dropped: &self.dropped,
        }
    }

    /// Return up to the last n events, oldest first.
    pub fn snapshot_last_n(&self, n: usize) -> Vec<DiagEvent> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let start = state.events.len().saturating_sub(n);
        state.events.iter().skip(start).copied().collect()
    }

    /// Count ordinary events shed because the local buffer was full.
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl RecordingGuard<'_> {
    /// Append an ordinary event and account for overflow before host publication.
    pub fn append_ordinary(&mut self, event: DiagEvent) {
        if self.state.events.len() >= BUFFER_CAP {
            self.state.events.pop_front();
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.state.events.push_back(event);
    }

    /// Consume a sequence number under the same lock used for the subsequent publication.
    pub fn next_observation_sequence(&mut self) -> u64 {
        let sequence = self.state.next_observation_sequence;
        self.state.next_observation_sequence = sequence.wrapping_add(1);
        sequence
    }

    /// Append an accepted signed observation after host publication.
    pub fn append_accepted_observation(&mut self, event: DiagEvent) {
        if self.state.events.len() == BUFFER_CAP {
            self.state.events.pop_front();
        }
        self.state.events.push_back(event);
    }
}
