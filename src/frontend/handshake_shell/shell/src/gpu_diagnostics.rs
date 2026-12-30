//! Bounded bridge from arbitrary owner threads to the shell loop's recorder and one V2 writer.

use std::cell::Cell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_diag_ring::{DiagEvent, DiagEventCode, DiagPhase, DiagSeverity};
use handshake_internal_diagnostics::TypedRecorder;
use handshake_vulkan_renderer::{
    ByteQuantity, GpuOwner, LedgerUsage, MemoryBudgetSource, MemorySnapshot, OwnerDiagnostics,
    OwnerEvent,
};

const CAPACITY: usize = 128;
const GPU: u64 = 0x4750_5500 << 32;
const LOSS: u16 = 2;

/// Only this module can issue a ring observation. Recorder-only rows never get one.
pub(crate) struct Observation(DiagEvent);

impl Observation {
    pub(crate) fn event(self) -> DiagEvent {
        self.0
    }
}

#[derive(Clone, Copy)]
struct Row {
    number: u16,
    module: u16,
    value: u64,
    degraded: bool,
}

impl Row {
    fn owner(event: OwnerEvent) -> Option<Self> {
        let module = event.subject().map_or(0, |subject| subject.module.0);
        let counters = event.counters();
        let number = event.code();
        // The owner's stable numeric table. Keep exactly one counter per row.
        let value = match number {
            8 | 14 => counters[2],            // retained or outstanding charged bytes
            17 | 20 | 24 | 27 => counters[1], // fault, holders or abandoned bytes
            1..=37 => counters[0],
            _ => return None,
        };
        Some(Self {
            number,
            module: u16::try_from(module).ok()?,
            value,
            degraded: event.is_degraded(),
        })
    }

    fn record(self, recorder: &TypedRecorder, origin: Instant, publish: &mut impl FnMut(Observation)) {
        let (phase, severity) = if self.degraded {
            (DiagPhase::Degraded, DiagSeverity::Warn)
        } else {
            (DiagPhase::End, DiagSeverity::Info)
        };
        let code = if self.number == LOSS {
            DiagEventCode::VulkanDeviceLost
        } else {
            DiagEventCode::Other
        };
        let mut thread = DefaultHasher::new();
        std::thread::current().id().hash(&mut thread);
        let mut recording = recorder.lock_recording();
        let event = DiagEvent::generic(
            code,
            phase,
            severity,
            thread.finish(),
            recording.next_observation_sequence(),
            GPU | (u64::from(self.number) << 16) | u64::from(self.module),
            self.value,
            0,
            u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX),
        );
        recording.append_ordinary(event);
        if !matches!(self.number, 4 | 8 | 10 | 11 | 21 | 23 | 25 | 31 | 32 | 34 | 35) {
            publish(Observation(event));
        }
    }
}

struct Sink {
    queue: SyncSender<Row>,
    pending: AtomicBool,
    dropped: AtomicU64,
    // bind_device numbers genuine generations from one. Zero means no overflow loss.
    overflow_loss: AtomicU64,
}

impl OwnerDiagnostics for Sink {
    fn record(&self, event: OwnerEvent) {
        let kept = match Row::owner(event) {
            None => false,
            Some(row) => {
                // A newer loss cannot overtake one still waiting outside the full queue.
                let replacing = row.number == LOSS && self.overflow_loss.load(Ordering::Acquire) != 0;
                if !replacing && self.queue.try_send(row).is_ok() {
                    true
                } else {
                    row.number == LOSS
                        && row.value != 0
                        && self.overflow_loss.swap(row.value, Ordering::AcqRel) == 0
                }
            }
        };
        if !kept {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.pending.store(true, Ordering::Release);
    }
}

#[derive(Default)]
struct Sampling {
    frames: Cell<u64>,
    last: Cell<Option<Instant>>,
    bytes: Cell<[Option<u64>; 3]>,
}

impl Sampling {
    fn changed(
        &self,
        frames: u64,
        now: Instant,
        read: impl FnOnce() -> [Option<u64>; 3],
        mut emit: impl FnMut(Row),
    ) {
        if frames <= self.frames.get() {
            return;
        }
        self.frames.set(frames);
        if self.last.get().is_some_and(|last| now.duration_since(last) < Duration::from_secs(1)) {
            return;
        }
        self.last.set(Some(now));
        let current = read();
        let previous = self.bytes.replace(current);
        for ((number, value), old) in [240, 241, 242].into_iter().zip(current).zip(previous) {
            let Some(bytes) = value else { continue };
            if value != old {
                emit(Row { number, module: 0, value: bytes, degraded: false });
            }
        }
    }
}

fn driver_bytes(snapshot: &MemorySnapshot) -> Option<u64> {
    if snapshot.source != MemoryBudgetSource::DriverEstimate || snapshot.heaps.is_empty() {
        return None;
    }
    snapshot.heaps.iter().try_fold(0_u64, |total, heap| match heap.usage {
        ByteQuantity::Estimated(bytes) => total.checked_add(bytes),
        _ => None,
    })
}

fn byte_samples(usage: LedgerUsage, snapshot: Option<&MemorySnapshot>) -> [Option<u64>; 3] {
    let driver = match (usage.device, snapshot) {
        (Some(device), Some(memory)) if !device.lost && device.generation == memory.generation => {
            driver_bytes(memory)
        }
        _ => None,
    };
    [
        Some(usage.charged_bytes),
        usage.staging_bytes.checked_add(usage.owned_staging_bytes),
        driver,
    ]
}

pub(crate) struct GpuDiagnostics {
    sink: Arc<Sink>,
    rows: Receiver<Row>,
    closed: Cell<bool>,
    sampling: Sampling,
}

impl Default for GpuDiagnostics {
    fn default() -> Self {
        let (queue, rows) = sync_channel(CAPACITY);
        Self {
            sink: Arc::new(Sink {
                queue,
                pending: AtomicBool::new(false),
                dropped: AtomicU64::new(0),
                overflow_loss: AtomicU64::new(0),
            }),
            rows,
            closed: Cell::new(false),
            sampling: Sampling::default(),
        }
    }
}

impl GpuDiagnostics {
    pub(crate) fn sink(&self) -> Arc<dyn OwnerDiagnostics> {
        self.sink.clone()
    }

    pub(crate) fn pending(&self) -> bool {
        !self.closed.get() && self.sink.pending.load(Ordering::Acquire)
    }

    pub(crate) fn drain(
        &self,
        close: bool,
        recorder: &TypedRecorder,
        origin: Instant,
        mut publish: impl FnMut(Observation),
    ) {
        if self.closed.get() {
            return;
        }
        self.closed.set(close);
        // Clear first so a racing producer always arranges another notice.
        self.sink.pending.swap(false, Ordering::AcqRel);
        for row in self.rows.try_iter().take(CAPACITY) {
            row.record(recorder, origin, &mut publish);
        }
        let dropped = self.sink.dropped.swap(0, Ordering::AcqRel);
        if dropped != 0 {
            Row { number: 0, module: 0, value: dropped, degraded: true }
                .record(recorder, origin, &mut publish);
        }
        let generation = self.sink.overflow_loss.swap(0, Ordering::AcqRel);
        if generation != 0 {
            Row { number: LOSS, module: 0, value: generation, degraded: true }
                .record(recorder, origin, &mut publish);
        }
    }

    pub(crate) fn presented(
        &self,
        frames: u64,
        owner: &GpuOwner,
        recorder: &TypedRecorder,
        origin: Instant,
        mut publish: impl FnMut(Observation),
    ) {
        if self.closed.get() {
            return;
        }
        self.sampling.changed(
            frames,
            Instant::now(),
            || {
                let usage = owner.usage();
                byte_samples(usage, owner.memory_snapshot().ok().as_ref())
            },
            |row| row.record(recorder, origin, &mut publish),
        );
    }
}

#[cfg(test)]
mod tests;
