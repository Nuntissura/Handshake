//! The independent evaluator runs each libtest case separately on a private desktop and observes both processes.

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
    assert_eq!(events.len(), 12);
    let is_refusal = |event: &DiagEvent| matches!(
        event.counter_a >> 16,
        0x4750_5500_0007 | 0x4750_5500_0021 | 0x4750_5500_0005 | 0x4750_5500_000c
    );
    let ordinary: Vec<_> = recorded.iter().copied().filter(is_refusal).collect();
    let retained: Vec<_> = events
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, row)| is_refusal(&row.event))
        .collect();
    assert_eq!((ordinary.len(), retained.len()), (6, 6));
    assert!(ordinary[0].sequence_id > 0);
    assert!(ordinary.windows(2).all(|pair| pair[0].sequence_id < pair[1].sequence_id));
    let expected = [
        (0x4750_5500_0007_00d6, 2),
        (0x4750_5500_0021_00d6, 2),
        (0x4750_5500_0005_00d6, 8),
        (0x4750_5500_0005_00d6, 9),
        (0x4750_5500_0005_00d6, 10),
        (0x4750_5500_000c_00d6, 11),
    ];
    for ((event, (index, row)), counters) in ordinary.iter().zip(retained).zip(expected) {
        assert!(index < 64, "outside the watcher tail");
        assert_eq!((event.counter_a, event.counter_b), counters);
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

fn port_refusals(owner: &handshake_vulkan_renderer::GpuOwner, client: handshake_vulkan_renderer::PortClient) {
    use handshake_vulkan_renderer::port::{self, ByteQuantity, ClientRefusal, DenialCode, GpuClientPort};

    let request = port::AdmissionRequest {
        operation: port::GpuOperation::Upload,
        operation_id: 2,
        module: port::ModuleRef(MODULE.0),
        client: port::ClientRef(1),
        device: port::DeviceRef::Id(client.device_id()),
        requested_bytes: 1,
        provenance: [0; 32],
    };
    let before = owner.usage();
    assert_eq!((before.attached_clients, before.open_claims, before.charged_bytes), (1, 0, 0));
    assert_eq!(client.admit(&request, &|| true).err(), Some(ClientRefusal::Canceled));
    let foreign = port::AdmissionRequest { module: port::ModuleRef(215), ..request };
    assert_eq!(
        client.admit(&foreign, &|| false).err(),
        Some(ClientRefusal::Denied(DenialCode::AttributionMismatch))
    );
    let wrong = port::AdmissionRequest { device: port::DeviceRef::Id(client.device_id() ^ 1), ..request };
    assert_eq!(
        client.admit(&wrong, &|| false).err(),
        Some(ClientRefusal::Denied(DenialCode::DeviceMismatch))
    );
    assert_eq!(owner.usage(), before);

    let grant = client.admit(&request, &|| false).expect("same attachment");
    let info = grant.info();
    assert_eq!((info.module, info.client, info.operation_id), (request.module, request.client, request.operation_id));
    assert_eq!((info.generation, info.budget_bytes), (1, 1));
    let held = owner.usage();
    assert_eq!((held.open_claims, held.charged_bytes), (1, 1));
    assert_eq!(client.rebind(&grant, &|| true).err(), Some(port::RebindRefusal::Canceled));
    assert_eq!(owner.usage(), held);
    assert_eq!(grant.info(), info);
    client.authorize(&grant).expect("original grant still live");
    let no_effect = port::Settlement {
        in_flight: 0,
        retained: ByteQuantity::Measured(0),
        peak: ByteQuantity::Measured(0),
        evictions: 0,
        native_driver: ByteQuantity::Unknown,
        outcome: port::SettleOutcome::NoEffect,
    };
    let receipt = client.settle(&grant, no_effect).expect("release unchanged reservation");
    assert_eq!((receipt.grant, receipt.settlement), (info, no_effect));
    assert_eq!(receipt.observed, port::WorkObserved::default());
    assert_eq!(receipt.disposition, port::ClaimDisposition::Closed);
    assert_eq!(receipt.released_bytes, 1);
    assert_eq!(owner.usage(), before);
    let counts = client.counters();
    assert_eq!((counts.denied, counts.canceled, counts.rebound), (2, 2, 0));
    assert_eq!((counts.admitted, counts.settled, counts.outstanding), (1, 1, 0));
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
    drop(claim);
    let counters = owner.counters();
    assert_eq!((counters.admitted, counters.charge_refused, counters.settled), (1, 1, 1));
    assert_eq!((counters.resources_made, counters.resources_ended, counters.submitted), (0, 0, 0));
    port_refusals(owner, client.into_port());
    assert_eq!((owner.counters().attached, owner.counters().settled), (1, 2));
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

fn revoke_after_submission(owner: &handshake_vulkan_renderer::GpuOwner) -> serde_json::Value {
    use handshake_vulkan_renderer::{
        AdmissionDenial, AuthorizationProvenance, AuthorizeRefusal, ClaimRequest, ClientId, DeviceFate,
        OperationId, OperationKind, SettleOutcome, SettleRefusal, Settlement, SubmissionObservation, SubmissionState,
    };

    let client = owner.attach_client(MODULE, ClientId(1)).expect("shell client");
    let request = ClaimRequest {
        operation: OperationKind::Render,
        operation_id: OperationId(1),
        reserve_bytes: 4096,
        provenance: AuthorizationProvenance([0; 32]),
    };
    let claim = client.admit(&request).expect("one reservation");
    let lease = client.lease(&claim).expect("hold the device until work ends");
    assert_eq!((lease.claim(), lease.generation()), (claim.id(), 1));
    let submission = client.submit(&claim, |_| Ok(())).expect("empty Vulkan submission");
    assert_eq!(submission.claim_info(), claim.info());
    assert_eq!((submission.sequence(), submission.generation()), (1, 1));
    // Pending is the ledger's observation before any poll, independent of hardware speed.
    assert_eq!(submission.state(), SubmissionState::Pending);
    assert_eq!(owner.revoke_client(MODULE, client.client()), 1);
    assert!(!client.is_attached());
    let refused = client.authorize(&claim).expect_err("revoked");
    assert_eq!(refused, AuthorizeRefusal::Revoked);
    let next = ClaimRequest { operation_id: OperationId(2), ..request };
    let denied = client.admit(&next).expect_err("detached");
    assert_eq!(denied, AdmissionDenial::ClientDetached);
    let cancel = Settlement::clean(SettleOutcome::Canceled);
    assert_eq!(cancel.in_flight, 0);
    let unsettled = client.settle(&claim, cancel).expect_err("the owner still counts the submission");
    assert_eq!(unsettled, SettleRefusal::InFlight { in_flight: 1 });
    drop(claim);
    let abandoned = owner.usage();
    assert_eq!((abandoned.open_claims, abandoned.revoked_claims, abandoned.abandoned_claims), (1, 1, 1));
    assert_eq!((abandoned.charged_bytes, abandoned.reserved_bytes), (4096, 4096));
    assert_eq!((abandoned.in_flight, abandoned.leases), (1, 1));
    assert_eq!(submission.state(), SubmissionState::Pending);

    let held = owner.close();
    assert!(!held.is_settled());
    assert_eq!(held.device, DeviceFate::Held { holders: 1 });
    assert_eq!((held.open_claims, held.retained_claims, held.charged_bytes), (1, 0, 4096));
    assert_eq!((held.in_flight, held.leases, held.lost_devices_held), (0, 1, 0));
    assert_eq!(submission.state(), SubmissionState::Finished(SubmissionObservation::Completed));
    lease.wait_release(std::time::Duration::ZERO).expect("close drained this lease's work");
    assert_eq!(owner.counters().reclaimed, 0);
    drop(lease);

    let released = owner.usage();
    assert_eq!((released.open_claims, released.retained_claims, released.charged_bytes), (0, 0, 0));
    assert_eq!((released.leases, released.in_flight, released.abandoned_claims, released.leaked_claims), (0, 0, 0, 0));
    let counts = owner.counters();
    assert_eq!((counts.admitted, counts.revoked, counts.abandoned, counts.reclaimed), (1, 1, 1, 1));
    assert_eq!((counts.submitted, counts.completed, counts.completed_lost, counts.completed_no_effect), (1, 1, 0, 0));
    assert_eq!((counts.settled, counts.double_release, counts.leaked, counts.device_losses), (0, 0, 0, 0));
    serde_json::json!({
        "generation": submission.generation(),
        "sequence": submission.sequence(),
        "submitted": counts.submitted,
        "revoked": counts.revoked,
        "authorize": refused.key(),
        "admit": denied.key(),
        "settle": unsettled.key(),
        "abandoned_bytes": abandoned.charged_bytes,
        "in_flight_before_close": abandoned.in_flight,
        "in_flight_at_close": held.in_flight,
        "leases_at_close": held.leases,
        "charged_at_close": held.charged_bytes,
        "completed": counts.completed,
        "reclaimed": counts.reclaimed,
        "leaked": counts.leaked,
        "remaining_bytes": released.charged_bytes,
        "open_claims": released.open_claims,
        "leases": released.leases,
    })
}

fn retained_rows(app: &ProgramApp, reader: &DiagRingReaderV2) -> (Vec<DiagEvent>, Vec<DiagEvent>) {
    // All recorded rows, including owner phases and the three recorder-only observations.
    let expected: [(u64, u64, u64); 15] = [
        (1, 0, 1), (1, 0, 2), (21, 214, 0), (4, 214, 4096),
        (13, 214, 1), (6, 214, 2), (5, 214, 7), (9, 214, 4), (24, 214, 4096),
        (1, 0, 6), (20, 0, 1), (14, 0, 4096), (1, 0, 7),
        (25, 214, 4096), (28, 0, 1),
    ];
    let recorded = app.recorder.snapshot_last_n(handshake_internal_diagnostics::BUFFER_CAP);
    assert_eq!(app.recorder.dropped_count(), 0);
    assert_eq!(recorded.len(), expected.len());
    let mut published = Vec::new();
    for (index, (event, (code, module, value))) in recorded.iter().zip(expected).enumerate() {
        assert_eq!(event.sequence_id, index as u64 + 1);
        assert_eq!(event.counter_a, 0x4750_5500_0000_0000 | (code << 16) | module);
        assert_eq!(event.counter_b, value);
        assert_eq!(event.event_code, DiagEventCode::Other.as_u16());
        let (phase, severity) = if matches!(code, 6 | 5 | 9 | 24 | 20 | 14) {
            (DiagPhase::Degraded, DiagSeverity::Warn)
        } else {
            (DiagPhase::End, DiagSeverity::Info)
        };
        assert_eq!((event.phase_marker, event.severity), (phase.as_u8(), severity.as_u8()));
        assert_eq!(event.metric_micros, 0);
        assert!(event.timestamp_nanos > 0 && event.is_survivable_ordinary());
        if !matches!(code, 21 | 4 | 25) {
            published.push(*event);
        }
    }
    let ring = reader.read_last_n(reader.capacity());
    assert_eq!((published.len(), ring.len()), (12, 12));
    for (event, row) in published.iter().zip(ring.iter().rev()) {
        assert!(DiagEventV2::ordinary(*event) == Some(*row));
    }
    (recorded, published)
}

#[test]
#[ignore = "retained shutdown: private x64 supervisor, required Vulkan GPU and standalone signed watcher"]
fn a_revoked_submission_drains_before_the_retained_device_is_released() {
    use std::rc::Rc;
    use crate::palmistry::{self, PalmistryWatcher, Seams};
    use crate::{DeviceAuthority, ProgramConfig, TestBinary};
    use handshake_shell_surface::{PresentConfig, PresentHost};

    let authority = DeviceAuthority::Test(TestBinary::declare("shell_retained_test"));
    let receipt = authority.receipt();
    assert!(receipt.contains("product=false device_authority=none"));
    println!("{receipt}");
    let directory = live::proof_dir("retained", "HANDSHAKE_PALMISTRY_EXE");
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
    let ledger = revoke_after_submission(host.owner());
    drop(host);
    app.record_gpu(true);
    let reader = DiagRingReaderV2::open(&path, inputs.launch_nonce).expect("nonce-bound V2 ring");
    let beat = reader.read_heartbeat().expect("pre-loop header");
    assert_eq!((beat.counter, beat.timestamp_nanos), (0, 0));
    let (recorded, events) = retained_rows(&app, &reader);
    drop(app);
    drop(lease);
    println!("HSK_GPU_MT214_RETAINED {}", serde_json::json!({
        "session_id": inputs.session.session_id,
        "parent_pid": std::process::id(),
        "ledger": ledger,
        "beats": beat.counter,
        "recorder_events": recorded.into_iter().map(live::event_fields).collect::<Vec<_>>(),
        "events": events.into_iter().map(live::event_fields).collect::<Vec<_>>(),
    }));
}
