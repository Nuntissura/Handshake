//! AC-001-1 / PT-001-A — round-trip + wrap-around proof, and AC-001-5 — foreign-map refusal.
//!
//! A `DiagRingWriter` writes N=2000 records (> capacity 1024, so the ring wraps) plus a heartbeat;
//! a SEPARATELY-constructed `DiagRingReader::open` on the SAME backing file reads the heartbeat and
//! the last 1024 records back, and the most-recent records match what was written. This is a real
//! second reader over the real shared map (no in-memory Vec stand-in), per the Spec-Realism Gate.

use std::path::PathBuf;

use handshake_diag_ring::ring::{debug_corrupt_byte, DEFAULT_CAPACITY};
use handshake_diag_ring::{DiagEvent, DiagRingReader, DiagRingWriter};

/// Unique backing-file path under the OS temp dir for this test (no spaces, CX-109A).
fn temp_ring_path(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("handshake-diag-test-{tag}-{pid}-{nanos}.ring"))
}

struct PathGuard(PathBuf);
impl Drop for PathGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn ring_roundtrip_wraps_and_reads_back() {
    let path = temp_ring_path("roundtrip");
    let _guard = PathGuard(path.clone());

    let capacity = DEFAULT_CAPACITY; // 1024
    let total: u64 = 2000; // > capacity => proves wrap-around

    // --- WRITER ---
    let writer = DiagRingWriter::create(&path, capacity).expect("create ring");
    assert_eq!(writer.capacity(), capacity);
    for i in 0..total {
        // Encode the global sequence index into sequence_id AND counter_a so the reader can verify
        // exactly which writes survived the wrap.
        let event = DiagEvent::resource_sample(
            /* thread_id */ 7,
            /* sequence_id */ i,
            /* cpu_milli (counter_a) */ i,
            /* rss_kb (counter_b) */ i * 2,
            /* metric_micros */ i * 3,
            /* timestamp_nanos */ 1_000 + i,
        );
        writer.write(event);
    }
    writer.write_heartbeat(/* counter */ 4242, /* timestamp_nanos */ 999_000);
    // Drop the writer to flush/close before the reader opens — proves a SEPARATE reader, not a
    // shared in-process object.
    drop(writer);

    // --- READER (separately constructed, same backing file) ---
    let reader = DiagRingReader::open(&path).expect("open ring");
    assert_eq!(reader.capacity(), capacity);

    // Heartbeat round-trips.
    let hb = reader.read_heartbeat().expect("heartbeat present");
    assert_eq!(hb.counter, 4242);
    assert_eq!(hb.timestamp_nanos, 999_000);

    // The last `capacity` records are the ones with sequence_id in [total-capacity, total).
    let records = reader.read_last_n(capacity);
    assert_eq!(
        records.len(),
        capacity as usize,
        "expected a full ring of {capacity} consistent records, got {}",
        records.len()
    );

    // read_last_n returns NEWEST first. The newest written had sequence_id = total-1.
    let newest = &records[0];
    assert_eq!(newest.sequence_id, total - 1, "newest record sequence_id");
    assert_eq!(newest.counter_a, total - 1);
    assert_eq!(newest.counter_b, (total - 1) * 2);
    assert_eq!(newest.timestamp_nanos, 1_000 + (total - 1));

    // The oldest surviving record (index capacity-1, newest-first) had sequence_id = total-capacity.
    let oldest_surviving = &records[capacity as usize - 1];
    assert_eq!(
        oldest_surviving.sequence_id,
        total - capacity as u64,
        "oldest surviving record after wrap"
    );

    // Every returned record must be one we actually wrote, in strict descending sequence order.
    for (offset, rec) in records.iter().enumerate() {
        let expected_seq = total - 1 - offset as u64;
        assert_eq!(
            rec.sequence_id, expected_seq,
            "record at newest-first offset {offset} should have sequence_id {expected_seq}"
        );
        assert_eq!(rec.thread_id, 7);
    }
}

#[test]
fn reader_refuses_foreign_map_bad_magic() {
    // AC-001-5: opening a backing file whose header magic does not match returns Err, not garbage.
    let path = temp_ring_path("badmagic");
    let _guard = PathGuard(path.clone());

    {
        let writer = DiagRingWriter::create(&path, 64).expect("create ring");
        writer.write(DiagEvent::heartbeat(1, 1, 1, 1));
    }
    // Corrupt the first magic byte.
    debug_corrupt_byte(&path, 0, 0x00).expect("corrupt magic");

    // DiagRingReader holds a live MmapMut and intentionally does not implement Debug, so match the
    // Result directly rather than via expect_err (which requires the Ok type to be Debug).
    match DiagRingReader::open(&path) {
        Ok(_) => panic!("must refuse a map with bad magic"),
        Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::InvalidData),
    }
}

#[test]
fn reader_refuses_too_small_file() {
    // AC-001-5 extension: a file smaller than the header is refused, not mapped as garbage.
    let path = temp_ring_path("tiny");
    let _guard = PathGuard(path.clone());
    std::fs::write(&path, b"not a ring").expect("write tiny file");

    match DiagRingReader::open(&path) {
        Ok(_) => panic!("must refuse a file smaller than the header"),
        Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::InvalidData),
    }
}

#[test]
fn additive_v2_roundtrip_preserves_v1_and_refuses_mixed_layouts() {
    use handshake_diag_ring::ring::{DiagRingReaderV2, DiagRingWriterV2};
    use handshake_diag_ring::schema::{DiagEventCode, DiagEventV2, DiagPhase, DiagSeverity};
    let path = temp_ring_path("v2-roundtrip");
    let _guard = PathGuard(path.clone());
    let nonce = [0x55; 16];
    let writer = DiagRingWriterV2::create(&path, 2, nonce).unwrap();
    assert!(DiagRingReader::open(&path).is_err());
    assert!(DiagRingReaderV2::open(&path, [0x56; 16]).is_err());
    let header = std::fs::read(&path).unwrap();
    assert_eq!(&header[8..12], &2u32.to_ne_bytes());
    assert_eq!(&header[12..16], &120u32.to_ne_bytes());
    assert_eq!(&header[48..64], &nonce);
    assert_eq!(header.len(), 64 + 2 * 128);
    let reader = DiagRingReaderV2::open(&path, nonce).unwrap();
    for sequence in 1..=3 {
        assert!(writer.write(DiagEventV2::behavior_observation(
            sequence,
            sequence + 10,
            sequence + 20,
            nonce,
            [0xaa; 32]
        )));
    }
    let records = reader.read_last_n(2);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].event.sequence_id, 3);
    assert_eq!(records[1].event.sequence_id, 2);
    assert_eq!(records[0].correlation_hmac, [0xaa; 32]);
    assert_eq!(records[0].observation_heartbeat_counter, 13);
    assert!(!writer.write(DiagEventV2::behavior_observation(
        4, 14, 24, [0x56; 16], [0xaa; 32]
    )));
    assert_eq!(reader.read_last_n(1)[0].event.sequence_id, 3);
    let device_loss = DiagEvent::vulkan_device_lost(5, 4, 30);
    assert_eq!(device_loss.event_code, 13);
    let ordinary = DiagEventV2::ordinary(device_loss).unwrap();
    assert!(writer.write(ordinary));
    assert!(reader.read_last_n(1).as_slice() == [ordinary]);
    let mut model_behavior = device_loss;
    model_behavior.event_code = 12;
    assert!(DiagEventV2::ordinary(model_behavior).is_none());
    let mut unknown = ordinary;
    unknown.event.event_code = u16::MAX - 1;
    assert!(!writer.write(unknown));

    let stalled = DiagEvent::present_stalled(7, 5, 101, 2, 15_000, 20_000_000);
    let recovered = DiagEvent::present_recovered(7, 6, 102, 3, 17_000, 22_000_000);
    for event in [stalled, recovered] {
        let ordinary = DiagEventV2::ordinary(event).unwrap();
        let mut with_provenance = ordinary;
        with_provenance.launch_nonce = nonce;
        assert!(!writer.write(with_provenance));
        assert!(writer.write(ordinary));
    }
    let records = reader.read_last_n(2);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].event, recovered);
    assert_eq!(records[1].event, stalled);
    for record in &records {
        let event = record.event;
        assert_eq!(event.event_code, 14);
        assert!(event.is_survivable_ordinary());
        assert_eq!(event._reserved, [0; 4]);
        assert_eq!(&bytemuck::bytes_of(record)[56..], &[0; 64]);
        assert_eq!(event.thread_id, 7);
    }
    assert_eq!(stalled.phase_marker, DiagPhase::Degraded.as_u8());
    assert_eq!(stalled.severity, DiagSeverity::Warn.as_u8());
    assert_eq!(stalled.sequence_id, 5);
    assert_eq!(stalled.counter_a, 101);
    assert_eq!(stalled.counter_b, 2);
    assert_eq!(stalled.metric_micros, 15_000);
    assert_eq!(stalled.timestamp_nanos, 20_000_000);
    assert_eq!(recovered.phase_marker, DiagPhase::Recovered.as_u8());
    assert_eq!(recovered.severity, DiagSeverity::Info.as_u8());
    assert_eq!(recovered.sequence_id, 6);
    assert_eq!(recovered.counter_a, 102);
    assert_eq!(recovered.counter_b, 3);
    assert_eq!(recovered.metric_micros, 17_000);
    assert_eq!(recovered.timestamp_nanos, 22_000_000);

    for (phase, severity, valid) in [
        (DiagPhase::Degraded, DiagSeverity::Warn, true),
        (DiagPhase::Recovered, DiagSeverity::Info, true),
        (DiagPhase::Degraded, DiagSeverity::Info, false),
        (DiagPhase::Recovered, DiagSeverity::Warn, false),
        (DiagPhase::Tick, DiagSeverity::Warn, false),
    ] {
        let raw = DiagEvent {
            phase_marker: phase.as_u8(),
            severity: severity.as_u8(),
            ..stalled
        };
        assert_eq!(raw.is_survivable_ordinary(), valid);
        assert_eq!(DiagEventV2::ordinary(raw).is_some(), valid);
        let generic = DiagEvent::generic(
            DiagEventCode::PresentStalled,
            phase,
            severity,
            raw.thread_id,
            raw.sequence_id,
            raw.counter_a,
            raw.counter_b,
            raw.metric_micros,
            raw.timestamp_nanos,
        );
        let mut expected = raw;
        if !valid {
            expected.event_code = DiagEventCode::Other.as_u16();
        }
        assert_eq!(generic, expected);
    }
    let mut dirty = recovered;
    dirty._reserved[0] = 1;
    assert!(!dirty.is_survivable_ordinary());
    assert!(DiagEventV2::ordinary(dirty).is_none());

    writer.write_heartbeat(100, 200);
    let heartbeat = reader.read_heartbeat().unwrap();
    assert_eq!(heartbeat.counter, 100);
    assert_eq!(heartbeat.timestamp_nanos, 200);
    drop(reader);
    drop(writer);
    debug_corrupt_byte(&path, 12, 56).unwrap();
    assert!(DiagRingReaderV2::open(&path, nonce).is_err());
    let v1path = temp_ring_path("v1-preserved");
    let _v1guard = PathGuard(v1path.clone());
    let v1writer = DiagRingWriter::create(&v1path, 2).unwrap();
    assert!(DiagRingReaderV2::open(&v1path, nonce).is_err());
    let v1reader = DiagRingReader::open(&v1path).unwrap();
    v1writer.write(DiagEvent::heartbeat(1, 2, 3, 4));
    assert_eq!(v1reader.read_last_n(1)[0].counter_a, 3);
    v1writer.write(device_loss);
    assert_eq!(v1reader.read_last_n(1), vec![device_loss]);
    v1writer.write(stalled);
    v1writer.write(recovered);
    assert_eq!(v1reader.read_last_n(2), vec![recovered, stalled]);
}
