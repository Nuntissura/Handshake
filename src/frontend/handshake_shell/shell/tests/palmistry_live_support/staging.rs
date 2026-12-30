//! The independent evaluator runs this one libtest case on a private desktop and observes both processes.

#[path = "mod.rs"]
#[allow(dead_code)]
mod live;

use super::{policy_of, ProgramApp, MODULE};
use handshake_diag_ring::ring::DiagRingReaderV2;
use handshake_diag_ring::schema::DiagEventV2;
use handshake_diag_ring::{DiagEvent, DiagEventCode, DiagPhase, DiagSeverity};

/// Match recorder order against the watcher's newest-first tail without constructing either observation.
fn refusals(app: &ProgramApp, reader: &DiagRingReaderV2) -> Vec<DiagEvent> {
    let recorded = app.recorder.snapshot_last_n(handshake_internal_diagnostics::BUFFER_CAP);
    assert_eq!(app.recorder.dropped_count(), 0);
    let events = reader.read_last_n(reader.capacity());
    let is_refusal = |event: &DiagEvent| matches!(event.counter_a >> 16, 0x4750_5500_0007 | 0x4750_5500_0021);
    let ordinary: Vec<_> = recorded.iter().copied().filter(is_refusal).collect();
    let retained: Vec<_> = events
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, row)| is_refusal(&row.event))
        .collect();
    assert_eq!((ordinary.len(), retained.len()), (2, 2));
    assert!(ordinary[0].sequence_id > 0 && ordinary[0].sequence_id < ordinary[1].sequence_id);
    let expected = [0x4750_5500_0007_00d6, 0x4750_5500_0021_00d6];
    for ((event, (index, row)), key) in ordinary.iter().zip(retained).zip(expected) {
        assert!(index < 64, "outside the watcher tail");
        assert_eq!((event.counter_a, event.counter_b), (key, 2));
        assert_eq!(event.event_code, DiagEventCode::Other.as_u16());
        assert_eq!(event.phase_marker, DiagPhase::Degraded.as_u8());
        assert_eq!(event.severity, DiagSeverity::Warn.as_u8());
        assert_eq!(event.metric_micros, 0);
        assert!(event.timestamp_nanos > 0 && event.is_survivable_ordinary());
        assert!(DiagEventV2::ordinary(*event) == Some(*row));
    }
    for event in recorded.iter().chain(events.iter().map(|row| &row.event)) {
        assert_ne!(event.event_code, DiagEventCode::Shutdown.as_u16());
        assert_ne!(event.counter_a, 0x4750_5500_0000_0000, "missing GPU observations");
    }
    ordinary
}

#[test]
#[ignore = "staging admission: private x64 supervisor, required Vulkan GPU and standalone signed watcher"]
fn a_refused_upload_reaches_the_pre_loop_recorder_and_signed_session() {
    use std::rc::Rc;
    use crate::palmistry::{self, PalmistryWatcher, Seams};
    use crate::{DeviceAuthority, ProgramConfig, TestBinary};
    use handshake_shell_surface::{PresentConfig, PresentHost};
    use handshake_vulkan_renderer::{
        AuthorizationProvenance, BufferMemory, BufferRequest, BufferUsage, ByteQuantity, ChargeRefusal,
        ClaimDisposition, ClaimRequest, ClientId, DeviceFate, OperationId, OperationKind, ResourceRefusal,
        SettleOutcome, Settlement, WorkObserved,
    };
    use serde_json::json;

    let authority = DeviceAuthority::Test(TestBinary::declare("shell_staging_test"));
    let receipt = authority.receipt();
    assert!(receipt.contains("product=false device_authority=none"));
    println!("{receipt}");
    let directory = live::proof_dir("staging", "HANDSHAKE_PALMISTRY_EXE");
    let path = directory.join("watcher.ring");
    let prepared = palmistry::prepare(Some(&path), &Seams::production());
    assert_eq!(prepared.degrade, None);
    let lease = prepared.lease.expect("the shell holds the lease");
    let inputs = prepared.inputs;
    let mut handle = palmistry_launch::launch_palmistry_signed_at(
        &palmistry_launch::resolve_palmistry_exe().expect("built watcher"),
        &inputs.session,
        &path,
        &inputs.control_socket,
        &lease,
        inputs.process_instance_id,
        inputs.launch_nonce,
        inputs.signing_seed(),
        inputs.transport_public_key,
    )
    .expect("signed launch");
    let registration = handle
        .registration_ready()
        .map(|(ready, birth)| (ready.identity.clone(), ready.public_verifier, birth));
    let watcher = PalmistryWatcher::from_handle(handle);
    let (id, public_verifier, birth) = registration.expect("authenticated live watcher");
    assert!(watcher.confirmed() && watcher.holds_watcher());
    live::publish_identity(
        &directory,
        (&inputs.session.session_id, inputs.process_instance_id, inputs.launch_nonce),
        &id,
        public_verifier,
        birth,
    );

    let config = ProgramConfig::new(Some(prepared.ring.expect("launcher's V2 ring")));
    let app = Rc::new(ProgramApp::new(config, Box::new(watcher)));
    let present = PresentConfig::new(policy_of(&authority), MODULE);
    let host = PresentHost::open(present, app.gpu.sink(), app.clone()).expect("required Vulkan device");
    let owner = host.owner();
    let client = owner.attach_client(MODULE, ClientId(1)).expect("shell client");
    let claim = client
        .admit(&ClaimRequest {
            operation: OperationKind::Upload,
            operation_id: OperationId(1),
            reserve_bytes: 1,
            provenance: AuthorizationProvenance([0; 32]),
        })
        .expect("one byte under the shell test policy");
    let before = owner.memory_use().expect("owner heap measurements");
    assert_eq!(before.resources, 0);
    assert!(!before.heaps.is_empty());
    assert!(before
        .heaps
        .iter()
        .all(|heap| heap.memory_objects == 0 && heap.bytes == ByteQuantity::Measured(0)));
    let upload = BufferRequest {
        size: 4096,
        usage: BufferUsage { transfer_src: true, ..BufferUsage::default() },
        memory: BufferMemory::Upload,
    };
    let refusal = client.create_buffer(&claim, &upload).err().expect("refused upload");
    let (reserved_bytes, charged_bytes, requested_bytes) = match refusal {
        ResourceRefusal::Charge(ChargeRefusal::ReservationExceeded {
            reserved_bytes,
            charged_bytes,
            requested_bytes,
        }) => Some((reserved_bytes, charged_bytes, requested_bytes)),
        _ => None,
    }
    .expect("the owner refused the charge against the upload reservation");
    assert_eq!((reserved_bytes, charged_bytes), (1, 0));
    assert!(requested_bytes >= upload.size);
    assert_eq!(owner.memory_use().expect("after refusal"), before);
    let usage = owner.usage();
    assert_eq!((usage.open_claims, usage.charged_bytes, usage.reserved_bytes), (1, 1, 1));
    assert_eq!((usage.owned_resources, usage.owned_bytes), (0, 0));
    assert_eq!((usage.owned_staging_bytes, usage.staging_bytes), (0, 0));
    let settled = client
        .settle(&claim, Settlement::clean(SettleOutcome::NoEffect))
        .expect("no work");
    assert_eq!(settled.claim, claim.info());
    assert_eq!(settled.settlement.outcome, SettleOutcome::NoEffect);
    assert_eq!(settled.observed, WorkObserved::default());
    assert_eq!(settled.disposition, ClaimDisposition::Closed);
    assert_eq!(settled.released_bytes, 1);
    drop((claim, client));
    let counters = owner.counters();
    assert_eq!((counters.admitted, counters.charge_refused, counters.settled), (1, 1, 1));
    assert_eq!((counters.resources_made, counters.resources_ended, counters.submitted), (0, 0, 0));
    let closed = owner.close();
    assert!(closed.is_settled(), "{closed:?}");
    assert_eq!(closed.device, DeviceFate::Destroyed);
    drop(host);
    app.record_gpu(true);

    let reader = DiagRingReaderV2::open(&path, inputs.launch_nonce).expect("nonce-bound V2 ring");
    let beat = reader.read_heartbeat().expect("pre-loop header");
    assert_eq!((beat.counter, beat.timestamp_nanos), (0, 0));
    let events = refusals(&app, &reader);
    // No loop ran. The evaluator checks retention after normal libtest exit without a shutdown ACK.
    drop(app);
    drop(lease);
    println!("HSK_GPU_MT214_STAGING {}", json!({
        "session_id": inputs.session.session_id,
        "parent_pid": std::process::id(),
        "operation": settled.claim.operation.key(),
        "generation": settled.claim.generation,
        "buffer_bytes": upload.size,
        "reserved_bytes": reserved_bytes,
        "charged_bytes": charged_bytes,
        "requested_bytes": requested_bytes,
        "reason": refusal.key(),
        "charge_refused": counters.charge_refused,
        "resources_made": counters.resources_made,
        "submitted": counters.submitted,
        "owned_staging_bytes": usage.owned_staging_bytes,
        "settlement": settled.settlement.outcome.key(),
        "released_bytes": settled.released_bytes,
        "open_claims": closed.open_claims,
        "remaining_bytes": closed.charged_bytes,
        "settled": closed.is_settled(),
        "beats": beat.counter,
        "events": events.into_iter().map(live::event_fields).collect::<Vec<_>>(),
    }));
}
