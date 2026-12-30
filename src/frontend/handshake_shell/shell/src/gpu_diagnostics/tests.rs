use super::*;
use handshake_diag_ring::schema::DiagEventV2;
use handshake_vulkan_renderer::{
    AuthorizationProvenance, ClaimLedger, ClaimRequest, ClientId, DeviceKey, HeapSample,
    MemoryPlacement, ModuleId, NullDiagnostics, OperationId, OperationKind, OwnerPhase,
    PolicyRevision, QuotaPolicy, Subject,
};

fn ledger() -> ClaimLedger {
    let policy = QuotaPolicy::Configured {
        revision: PolicyRevision(7),
        limit_bytes: 4096,
        max_claims: 1,
        max_in_flight_per_claim: 1,
    };
    let ledger = ClaimLedger::new(policy, Arc::new(NullDiagnostics));
    ledger.bind_device(DeviceKey { vendor_id: 1, device_id: 2, device_uuid: [3; 16] });
    ledger
}

fn subject(module: u32) -> Subject {
    Subject {
        module: ModuleId(module),
        client: ClientId(43),
        claim: None,
        operation_id: Some(OperationId(u128::MAX)),
        generation: 71,
    }
}

#[test]
fn all_owner_rows_have_exact_counters_severity_and_only_the_selected_v2_records() {
    use OwnerEvent::*;

    // Row 11 requires an opaque claim ID. Obtain one through the real, device-free ledger.
    let ledger = ledger();
    let subject = subject(65535);
    let client = ledger.attach(subject.module, subject.client).unwrap();
    let claim = client.admit(&ClaimRequest {
        operation: OperationKind::Render,
        operation_id: OperationId(83),
        reserve_bytes: 50,
        provenance: AuthorizationProvenance([8; 32]),
    }).unwrap();
    let superseded = claim.id();
    let events = [
        Phase { phase: OwnerPhase::Opening, generation: 91 },
        VulkanDeviceLost { generation: 2 },
        Unavailable { reason: 3, vk_result: -91 },
        Admitted { subject, reserved_bytes: 4 },
        AdmissionDenied { subject, reason: 5 },
        AuthorizeRefused { subject, reason: 6 },
        ChargeRefused { subject, reason: 7 },
        Settled { subject, outcome: 91, released_bytes: 92, retained_bytes: 8 },
        SettleRefused { subject, reason: 9 },
        RetainedReleased { subject, released_bytes: 10 },
        ClaimRebound { subject, superseded },
        ClaimRebindRefused { subject, reason: 12 },
        ClientRevoked { subject, claims: 13 },
        ShutdownOutstanding { open_claims: 91, retained_claims: 92, charged_bytes: 14 },
        SubmitRefused { subject, reason: 15 },
        SubmissionRefused { subject, reason: 16 },
        DeviceFault { generation: 91, fault: 17, vk_result: -92 },
        GenerationRetired { generation: 18, resolved: 91 },
        DeviceRebindRefused { reason: 19 },
        DeviceRetainedAtClose { generation: 91, holders: 20 },
        ClientAttached { subject },
        AttachRefused { subject, reason: 22 },
        ClientDropped { subject, claims: 23 },
        ClaimAbandoned { subject, in_flight: 91, charged_bytes: 24 },
        ClaimReclaimed { subject, released_bytes: 25 },
        ClaimLeaked { subject, leaked_bytes: 26 },
        LostDeviceSetAside { generation: 91, holders: 27 },
        RetainedDeviceDestroyed { generation: 28, resolved: 91 },
        DeviceLeaked { generation: 29 },
        DeviceCreatingAtClose,
        ResourceMade { subject, bytes: 31 },
        ResourceEnded { subject, bytes: 32 },
        ResourceRefused { subject, reason: 33 },
        SwapchainChanged { subject, swapchain: 34, width: 91, height: 92 },
        SwapchainEnded { subject, swapchain: 35 },
        PresentRefused { subject, reason: 36 },
        AccessRefused { subject, reason: 37 },
    ];
    let gpu = GpuDiagnostics::default();
    let sink = gpu.sink();
    let recorder = TypedRecorder::default();
    let origin = Instant::now();
    for event in events {
        sink.record(event);
    }
    assert!(gpu.pending());
    let mut published = Vec::new();
    gpu.drain(false, &recorder, origin, |row| {
        let v2 = DiagEventV2::ordinary(row.event()).unwrap();
        assert!(v2.event.is_survivable_ordinary());
        assert_eq!(v2.launch_nonce, [0; 16]);
        assert_eq!(v2.correlation_hmac, [0; 32]);
        published.push(v2.event);
    });
    assert!(!gpu.pending());
    let records = recorder.snapshot_last_n(128);
    assert_eq!(records.len(), 37);
    let mut selected = Vec::new();
    for (index, record) in records.iter().enumerate() {
        let number = index as u64 + 1;
        let module = if matches!(number, 4..=13 | 15 | 16 | 21..=26 | 31..=37) { 65535 } else { 0 };
        let value = match number {
            11 => superseded.get(),
            21 | 30 => 0,
            _ => number,
        };
        let (phase, severity) = if events[index].is_degraded() {
            (DiagPhase::Degraded, DiagSeverity::Warn)
        } else {
            (DiagPhase::End, DiagSeverity::Info)
        };
        assert_eq!(record.sequence_id, number);
        assert_eq!(record.event_code, if number == 2 { 13 } else { 65535 });
        assert_eq!(record.phase_marker, phase.as_u8());
        assert_eq!(record.severity, severity.as_u8());
        assert_eq!(record.counter_a, 0x4750_5500_0000_0000 | number << 16 | module);
        assert_eq!(record.counter_b, value);
        assert_eq!(record.metric_micros, 0);
        if matches!(number, 1..=3 | 5..=7 | 9 | 12..=20 | 22 | 24 | 26..=30 | 33 | 36 | 37) {
            selected.push(*record);
        }
    }
    assert_eq!(published, selected);
}

#[test]
fn overflow_counts_only_drops_preserves_latest_loss_and_closes_once() {
    let gpu = GpuDiagnostics::default();
    let sink = gpu.sink();
    let recorder = TypedRecorder::default();
    let origin = Instant::now();
    sink.record(OwnerEvent::ChargeRefused { subject: subject(65536), reason: 1 });
    for reserved_bytes in 1..=128 {
        sink.record(OwnerEvent::Admitted { subject: subject(48), reserved_bytes });
    }
    sink.record(OwnerEvent::DeviceCreatingAtClose);
    sink.record(OwnerEvent::VulkanDeviceLost { generation: 125 });
    sink.record(OwnerEvent::VulkanDeviceLost { generation: 127 });
    let mut published = Vec::new();
    gpu.drain(true, &recorder, origin, |row| published.push(row.event()));
    assert_eq!(published.len(), 2);
    let summary = published[0];
    assert_eq!((summary.event_code, summary.counter_a, summary.counter_b), (65535, GPU, 3));
    assert_eq!(summary.phase_marker, DiagPhase::Degraded.as_u8());
    assert_eq!(summary.severity, DiagSeverity::Warn.as_u8());
    let loss = published[1];
    assert_eq!((loss.event_code, loss.counter_a, loss.counter_b), (13, GPU | 2 << 16, 127));
    assert_eq!(loss.phase_marker, DiagPhase::Degraded.as_u8());
    assert_eq!(loss.severity, DiagSeverity::Warn.as_u8());
    sink.record(OwnerEvent::DeviceCreatingAtClose);
    assert!(!gpu.pending());
    gpu.drain(true, &recorder, origin, |_| panic!("already closed"));
    assert_eq!(recorder.snapshot_last_n(256).len(), 130);
    assert_eq!(recorder.snapshot_last_n(2), published);
}

#[test]
fn a_producer_during_publication_cannot_extend_the_drain_or_lose_the_next_notice() {
    let gpu = GpuDiagnostics::default();
    let sink = gpu.sink();
    let recorder = TypedRecorder::default();
    let origin = Instant::now();
    sink.record(OwnerEvent::DeviceCreatingAtClose);
    let mut count = 0;
    gpu.drain(false, &recorder, origin, |_| {
        count += 1;
        assert!(count <= 128);
        sink.record(OwnerEvent::DeviceCreatingAtClose);
    });
    assert_eq!(count, 128);
    assert!(gpu.pending());
    gpu.drain(false, &recorder, origin, |_| count += 1);
    assert_eq!(count, 129);
    assert!(!gpu.pending());
}

#[test]
fn active_frames_sample_only_changes_and_never_fill_unknowns_with_zero() {
    let sampling = Sampling::default();
    let start = Instant::now();
    let second = Duration::from_secs(1);
    let mut observed = Vec::new();
    let recorder = TypedRecorder::default();
    let mut emit = |row: Row| {
        row.record(&recorder, start, &mut |observation| {
            let event = observation.event();
            assert_eq!(event.event_code, 65535);
            assert_eq!(event.counter_a & 0xffff_ffff_0000_ffff, GPU);
            assert_eq!(event.phase_marker, DiagPhase::End.as_u8());
            assert_eq!(event.severity, DiagSeverity::Info.as_u8());
            observed.push(((event.counter_a >> 16) & 0xffff, event.counter_b));
        });
    };
    sampling.changed(0, start, || panic!("idle"), &mut emit);
    sampling.changed(1, start, || [Some(71), Some(3), Some(5)], &mut emit);
    sampling.changed(2, start + second / 2, || panic!("too soon"), &mut emit);
    sampling.changed(2, start + second, || panic!("no new presentation"), &mut emit);
    sampling.changed(3, start + second, || [Some(71), Some(4), None], &mut emit);
    sampling.changed(4, start + second * 2, || [Some(0), Some(4), Some(5)], &mut emit);
    assert_eq!(observed, [(240, 71), (241, 3), (242, 5), (241, 4), (240, 0), (242, 5)]);
}

#[test]
fn staging_is_counted_once_and_driver_estimates_must_be_complete_and_current() {
    let mut usage = ledger().usage();
    usage.charged_bytes = 900;
    usage.staging_bytes = 41;
    usage.owned_staging_bytes = 10;
    usage.owned_bytes = 70;
    let heap = |index, bytes| HeapSample {
        index,
        size_bytes: 2048,
        device_local: true,
        placement: MemoryPlacement::Unknown,
        budget: ByteQuantity::Unknown,
        usage: ByteQuantity::Estimated(bytes),
    };
    let mut memory = MemorySnapshot {
        generation: 1,
        source: MemoryBudgetSource::DriverEstimate,
        heaps: vec![heap(0, 204), heap(1, 0), heap(2, 13)],
    };
    assert_eq!(byte_samples(usage, Some(&memory)), [Some(900), Some(51), Some(217)]);
    assert_eq!(byte_samples(usage, None)[2], None);
    memory.generation = 2;
    assert_eq!(byte_samples(usage, Some(&memory))[2], None);
    memory.generation = 1;
    memory.source = MemoryBudgetSource::Unavailable;
    assert_eq!(byte_samples(usage, Some(&memory))[2], None);
    memory.source = MemoryBudgetSource::DriverEstimate;
    memory.heaps[1].usage = ByteQuantity::Estimated(u64::MAX);
    assert_eq!(byte_samples(usage, Some(&memory))[2], None);
    memory.heaps[1].usage = ByteQuantity::Unknown;
    assert_eq!(byte_samples(usage, Some(&memory))[2], None);
    memory.heaps.clear();
    usage.staging_bytes = u64::MAX;
    assert_eq!(byte_samples(usage, Some(&memory)), [Some(900), None, None]);
}
