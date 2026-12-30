//! The owner on the machine's real Vulkan device, through its public surface: open, attach, lease, real work with a
//! readback, observe, settle, reclaim and close.
//!
//! No window and no surface. A machine without an acceptable device fails; see `support/gpu_env.rs`. Faults a healthy
//! machine does not produce are in the crate's unit tests (`src/owner/fault_tests.rs`).

mod support;

use handshake_vulkan_renderer::{
    AdmissionDenial, AttachRefusal, AuthorizeRefusal, ByteQuantity, ClientId, DeviceClass,
    DeviceFate, DeviceHealth, DeviceRebindRefusal, GpuClient, GpuOwner, MemoryBudgetSource,
    ModuleId, NullDiagnostics, OwnerEvent, QuotaPolicy, RecordAborted, SettleOutcome,
    SettleRefusal, Settlement,
    SubmissionObservation, SubmissionRefusal, SubmissionState, SubmitRefusal, Unavailable,
    DESCRIPTOR, MAX_WAIT,
};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};
use support::gpu_env::{in_own_process, open, ran_in_its_own_process, DOZEN, ONLY_DRIVERS};
use support::gpu_work::{heaps_by_the_driver, Worker};
use support::{bounded_policy, policy, request};

const COMPLETED: SubmissionState = SubmissionState::Finished(SubmissionObservation::Completed);
const QUOTA: u64 = 1 << 30;

fn attach(owner: &GpuOwner, module: u32, client: u64) -> GpuClient {
    owner
        .attach_client(ModuleId(module), ClientId(client))
        .expect("free")
}

fn worker(client: &GpuClient) -> Worker {
    let claim = client.admit(&request(Worker::RESERVE)).expect("fits");
    Worker::new(client, claim)
}

#[test]
fn the_process_has_one_owner_on_a_hardware_device() {
    in_own_process!();
    let Some((owner, log)) = open(policy(QUOTA)) else {
        return;
    };
    let identity = owner.identity();
    assert!(!matches!(
        identity.class,
        DeviceClass::Cpu | DeviceClass::Other
    ));
    assert_eq!(identity.api_version[0], 1);
    assert!(identity.api_version[1] >= 3);
    for feature in &identity.features {
        assert!(DESCRIPTOR.contains(&format!("\"{feature}\"")), "{feature}");
    }
    let device = owner.device().expect("bound");
    assert_eq!(
        (device.key, device.generation, device.lost),
        (identity.key, 1, false)
    );
    assert_eq!(
        GpuOwner::open(policy(1), Arc::new(NullDiagnostics)).err(),
        Some(Unavailable::OwnerAlreadyOpen)
    );
    let client = attach(&owner, 1, 1);
    assert_eq!(client.identity().key, identity.key);
    assert_eq!(
        owner.attach_client(ModuleId(1), ClientId(1)).err(),
        Some(AttachRefusal::AlreadyAttached)
    );

    let memory = owner.memory_snapshot().expect("bound");
    assert!(!memory.heaps.is_empty());
    // Set beside what the driver answers to somebody else, and not beside the rule the owner follows itself.
    let claim = client.admit(&request(1)).expect("fits");
    let lease = client.lease(&claim).expect("authorized");
    let expected = heaps_by_the_driver(lease.handles().expect("may use its device"));
    let seen: Vec<_> = memory
        .heaps
        .iter()
        .map(|heap| (heap.size_bytes, heap.placement))
        .collect();
    assert_eq!(seen, expected);
    let budget_enabled = identity.extensions.contains(&"VK_EXT_memory_budget");
    assert_eq!(
        memory.source,
        if budget_enabled {
            MemoryBudgetSource::DriverEstimate
        } else {
            MemoryBudgetSource::Unavailable
        }
    );
    for heap in &memory.heaps {
        for sample in [heap.budget, heap.usage] {
            if budget_enabled {
                assert!(matches!(sample, ByteQuantity::Estimated(_)), "{sample:?}");
            } else {
                assert_eq!(sample, ByteQuantity::Unknown);
            }
        }
    }
    drop(lease);
    let nothing = Settlement::clean(SettleOutcome::NoEffect);
    assert!(client.settle(&claim, nothing).is_ok());

    assert_eq!(owner.probe(MAX_WAIT), Ok(DeviceHealth::Idle));
    assert_eq!(owner.poll(), Ok(()));
    assert_eq!(client.poll(), Ok(()));
    assert_eq!(owner.rebind_device(), Err(DeviceRebindRefusal::NotLost));
    let report = owner.close();
    assert!(report.is_settled(), "{report:?}");
    assert_eq!(owner.close(), report);
    assert_eq!(owner.rebind_device(), Err(DeviceRebindRefusal::Closed));
    assert!(owner.memory_snapshot().is_err());
    assert!(owner.probe(MAX_WAIT).is_err() && client.poll().is_err());
    assert_eq!(
        owner.attach_client(ModuleId(2), ClientId(1)).err(),
        Some(AttachRefusal::Closed)
    );
    assert_eq!(
        log.count(OwnerEvent::GenerationRetired {
            generation: 1,
            resolved: 0
        }),
        1
    );
    // Closed is enough: the slot is free although the handles still exist.
    let Some((again, _)) = open(policy(1)) else {
        panic!("the same device opens again")
    };
    assert!(again.close().is_settled());
}

#[test]
fn a_device_without_a_quota_admits_nothing() {
    in_own_process!();
    let Some((owner, _)) = open(QuotaPolicy::Unavailable) else {
        return;
    };
    assert_eq!(
        attach(&owner, 1, 1)
            .admit(&request(0))
            .expect_err("no quota"),
        AdmissionDenial::HostQuotaUnavailable
    );
    assert!(owner.close().is_settled());
}

#[test]
fn studio_grants_drive_the_owners_real_queue_and_quota() {
    use handshake_vulkan_renderer::{
        port::{self as p, ClientRefusal::Denied, DenialCode, GpuClientPort},
        AttachmentFormat, BufferMemory, BufferRequest, BufferUsage, Extent, ImageLayout,
        ImageRequest, ImageUsage,
    };
    in_own_process!();
    let Some((owner, log)) = open(policy(QUOTA)) else {
        return;
    };
    let client = attach(&owner, 1, 1).into_port();
    let other = attach(&owner, 1, 2).into_port();
    let device_id = client.device_id();
    assert_eq!(device_id, other.device_id());
    let ask = p::AdmissionRequest {
        operation: p::GpuOperation::Render,
        operation_id: u128::from(u64::MAX) + 77,
        module: p::ModuleRef(1),
        client: p::ClientRef(1),
        device: p::DeviceRef::Id(device_id),
        requested_bytes: QUOTA,
        provenance: [9; 32],
    };
    let ready = || false;
    assert_eq!(
        client.admit(&ask, &|| true).err(),
        Some(p::ClientRefusal::Canceled)
    );
    assert_eq!(
        other.admit(&ask, &ready).err(),
        Some(Denied(DenialCode::AttributionMismatch))
    );
    let wrong = p::AdmissionRequest {
        device: p::DeviceRef::Id(device_id ^ 1),
        ..ask
    };
    assert_eq!(
        client.admit(&wrong, &ready).err(),
        Some(Denied(DenialCode::DeviceMismatch))
    );
    assert_eq!(owner.usage().charged_bytes, 0);
    assert!(log
        .events()
        .iter()
        .any(|e| matches!(e, OwnerEvent::AdmissionDenied { reason: 10, .. })));

    let grant = client.admit(&ask, &ready).unwrap();
    let info = grant.info();
    assert_eq!(
        (info.backend, info.issuer),
        (p::Backend::Vulkan, p::GrantIssuer::Host)
    );
    assert_eq!(
        (info.device_id, info.operation_id),
        (device_id, ask.operation_id)
    );
    assert_eq!((info.policy_revision, info.budget_bytes), (7, QUOTA));
    assert_eq!(
        other.lease(&grant).err(),
        Some(Denied(DenialCode::StaleGrant))
    );
    assert_eq!(
        other
            .submit(&grant, |_| panic!("foreign grant recorded"))
            .err(),
        Some(SubmitRefusal::NotAuthorized(AuthorizeRefusal::Unknown))
    );
    assert_eq!(
        client.admit(&ask, &ready).err(),
        Some(Denied(DenialCode::BudgetExceeded {
            requested_bytes: QUOTA
        }))
    );
    assert_eq!(
        client.rebind(&grant, &|| true).err(),
        Some(p::RebindRefusal::Canceled)
    );
    let lease = client.lease(&grant).unwrap();
    assert_eq!(
        (lease.claim().get(), lease.generation()),
        (info.id, info.generation)
    );
    let image = client
        .create_image(
            &grant,
            &ImageRequest {
                format: AttachmentFormat::Rgba8Unorm,
                extent: Extent {
                    width: 1,
                    height: 1,
                },
                usage: ImageUsage::OFFSCREEN,
            },
        )
        .unwrap();
    let buffer = client
        .create_buffer(
            &grant,
            &BufferRequest {
                size: 4,
                usage: BufferUsage::READBACK,
                memory: BufferMemory::Readback,
            },
        )
        .unwrap();
    let usage = owner.usage();
    assert!(usage.owned_bytes > usage.owned_staging_bytes && usage.owned_staging_bytes >= 4);
    let submitted = client
        .submit(&grant, |recording| {
            recording
                .clear(
                    &image,
                    ImageLayout::Undefined,
                    [1.0, 0.0, 1.0, 1.0],
                    ImageLayout::TransferSrc,
                )
                .map_err(|_| RecordAborted)?;
            recording
                .read_back(
                    &image,
                    ImageLayout::TransferSrc,
                    &buffer,
                    ImageLayout::ShaderRead,
                )
                .map_err(|_| RecordAborted)
        })
        .unwrap();
    let claim = submitted.claim_info();
    assert_eq!(
        (claim.id.get(), claim.device),
        (info.id, owner.identity().key)
    );
    assert!(claim.provenance.0 == ask.provenance && claim.operation_id.0 == ask.operation_id);
    assert_eq!(
        (client.counters().in_flight, other.counters().in_flight),
        (1, 0)
    );
    let done = p::Settlement {
        in_flight: 0,
        retained: p::ByteQuantity::Measured(0),
        peak: p::ByteQuantity::Measured(usage.owned_bytes),
        evictions: 0,
        native_driver: p::ByteQuantity::Unknown,
        outcome: p::SettleOutcome::Completed,
    };
    assert_eq!(
        client.settle(&grant, done),
        Err(p::SettleError::InFlight { in_flight: 1 })
    );
    assert_eq!(client.wait(&submitted, MAX_WAIT), Ok(COMPLETED));
    let mut pixel = [0; 4];
    buffer.read(0, &mut pixel).unwrap();
    assert_eq!(pixel, [255, 0, 255, 255]);
    drop((image, buffer, lease));
    client.poll().unwrap();
    assert_eq!(other.settle(&grant, done), Err(p::SettleError::StaleGrant));
    let receipt = client.settle(&grant, done).unwrap();
    assert_eq!((receipt.grant, receipt.settlement), (info, done));
    assert_eq!(
        (receipt.observed.completed, receipt.released_bytes),
        (1, QUOTA)
    );
    assert_eq!(
        client.settle(&grant, done),
        Err(p::SettleError::DoubleRelease)
    );
    let retained = client.admit(&ask, &ready).unwrap();
    let class = p::ChargeClass::Staging;
    client.charge(&retained, class, 12).unwrap();
    owner.revoke_client(ModuleId(1), ClientId(1));
    assert_eq!(
        client.authorize(&retained),
        Err(Denied(DenialCode::Revoked))
    );
    client.discharge(&retained, class, 4).unwrap();
    let kept = client
        .settle_residency(
            &retained,
            class,
            p::Settlement {
                outcome: p::SettleOutcome::Canceled,
                retained: p::ByteQuantity::Measured(8),
                peak: p::ByteQuantity::Measured(12),
                ..done
            },
        )
        .unwrap();
    assert_eq!(kept.released_bytes, QUOTA - 8);
    assert_eq!(owner.usage().charged_bytes, 8);
    assert_eq!(
        client.release_retained(&retained).unwrap().released_bytes,
        8
    );
    let counts = client.counters();
    assert_eq!(
        (counts.admitted, counts.settled, counts.retained_released),
        (2, 2, 1)
    );
    assert_eq!(
        (counts.outstanding, counts.in_flight, counts.double_release),
        (0, 0, 1)
    );
    assert_eq!(
        (other.counters().stale_grant, other.counters().admitted),
        (3, 0)
    );
    assert_eq!(owner.usage().charged_bytes, 0);
    assert!(owner.close().is_settled());
}

#[test]
fn real_work_is_observed_complete_only_when_the_gpu_did_it() {
    in_own_process!();
    let Some((owner, log)) = open(policy(QUOTA)) else {
        return;
    };
    let client = attach(&owner, 1, 1);
    let worker = worker(&client);
    assert_eq!(owner.usage().committed_bytes, worker.work.allocated_bytes());
    let events = log.events().len();
    for round in 1..=8u32 {
        let value = 0xA5A5_0000 | round;
        assert!(!worker.work.holds(value));
        let submission = client
            .submit(&worker.claim, |recording| {
                assert_eq!(recording.generation(), 1);
                worker.work.record(recording, value);
                Ok(())
            })
            .expect("submits");
        assert_eq!(
            (submission.generation(), submission.sequence()),
            (1, u64::from(round))
        );
        assert_eq!(submission.claim_info(), worker.claim.info());
        assert_eq!(client.wait(&submission, MAX_WAIT), Ok(COMPLETED));
        assert!(
            worker.work.holds(value),
            "completed before the GPU was done"
        );
        assert_eq!(client.observe(&submission), Ok(COMPLETED));
    }
    assert_eq!(owner.usage().in_flight, 0);
    assert_eq!(log.events().len(), events, "ordinary work emits no event");
    let done = Settlement::clean(SettleOutcome::Completed);
    assert_eq!(
        client.settle(&worker.claim, done),
        Err(SettleRefusal::LeaseOutstanding { leases: 1 })
    );
    let claim = worker.let_go(&client);
    assert!(matches!(
        client.settle(&claim, Settlement::clean(SettleOutcome::NoEffect)),
        Err(SettleRefusal::OutcomeContradicted { .. })
    ));
    let receipt = client.settle(&claim, done).expect("settles");
    assert_eq!(
        (receipt.released_bytes, receipt.observed.completed),
        (Worker::RESERVE, 8)
    );
    assert_eq!(
        client.settle(&claim, done),
        Err(SettleRefusal::DoubleRelease)
    );
    assert!(matches!(
        client.submit(&claim, |_| Ok(())),
        Err(SubmitRefusal::NotAuthorized(AuthorizeRefusal::Settled))
    ));
    assert!(owner.close().is_settled());
}

#[test]
fn a_recording_that_ends_without_work_submits_nothing() {
    in_own_process!();
    let Some((owner, _)) = open(policy(QUOTA)) else {
        return;
    };
    let client = attach(&owner, 1, 1);
    let claim = client.admit(&request(16)).expect("fits");
    assert_eq!(
        client.submit(&claim, |_| Err(RecordAborted)).err(),
        Some(SubmitRefusal::RecordAborted)
    );
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.submit(&claim, |_| -> Result<(), RecordAborted> {
            panic!("recording failed")
        })
    }));
    assert!(panicked.is_err());
    // Revoked while recording: the second authorization refuses it.
    let revoked = client.submit(&claim, |_| {
        owner.revoke_client(claim.info().module, claim.info().client);
        Ok(())
    });
    assert_eq!(
        revoked.err(),
        Some(SubmitRefusal::NotAuthorized(AuthorizeRefusal::Revoked))
    );
    assert_eq!(
        (owner.usage().in_flight, owner.counters().submitted),
        (0, 0)
    );
    let canceled = Settlement::clean(SettleOutcome::Canceled);
    assert!(client.settle(&claim, canceled).is_ok());
    assert_eq!(
        client.admit(&request(1)).expect_err("revoked"),
        AdmissionDenial::ClientDetached
    );
    // The owner is usable after all of it, by the client itself with a new handle.
    let again = attach(&owner, 1, 1);
    let worker = worker(&again);
    let submission = again
        .submit(&worker.claim, |recording| {
            worker.work.record(recording, 5);
            Ok(())
        })
        .expect("submits");
    assert_eq!(again.wait(&submission, MAX_WAIT), Ok(COMPLETED));
    assert!(worker.work.holds(5));
    worker.settle(&again);
    assert!(owner.close().is_settled());
}

/// Four clients submit from four threads without waiting between submissions, so that they meet at the queue. Values
/// that reach the queue in another order than they were handed out fail the submission.
#[test]
fn concurrent_clients_share_one_queue_in_fence_order() {
    const CLIENTS: u32 = 4;
    const ROUNDS: u32 = 16;
    in_own_process!();
    let Some((owner, _)) = open(bounded_policy(QUOTA, 8, ROUNDS)) else {
        return;
    };
    let clients: Vec<_> = (1..=CLIENTS)
        .map(|module| attach(&owner, module, 1))
        .collect();
    let workers: Vec<_> = clients.iter().map(worker).collect();
    let barrier = Barrier::new(clients.len());
    let mut submissions: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = clients
            .iter()
            .zip(&workers)
            .map(|(client, worker)| {
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    (1..=ROUNDS)
                        .map(|round| {
                            let value = (client.module().0 << 16) | round;
                            client.submit(&worker.claim, |recording| {
                                worker.work.record(recording, value);
                                Ok(())
                            })
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        threads
            .into_iter()
            .flat_map(|thread| thread.join().expect("no panic"))
            .map(|submission| submission.expect("submits"))
            .collect()
    });
    submissions.sort_by_key(|submission| submission.sequence());
    let values: Vec<_> = submissions.iter().map(|one| one.sequence()).collect();
    assert_eq!(
        values,
        (1..=u64::from(CLIENTS * ROUNDS)).collect::<Vec<u64>>()
    );
    let last = submissions.last().expect("some");
    let its_client = &clients[(last.claim_info().module.0 - 1) as usize];
    assert_eq!(its_client.wait(last, MAX_WAIT), Ok(COMPLETED));
    // One fence for all of them: its value ends every submission before it, whoever asked.
    assert!(submissions.iter().all(|one| one.state() == COMPLETED));
    for (client, worker) in clients.iter().zip(workers) {
        assert!(worker.work.holds((client.module().0 << 16) | ROUNDS));
        worker.settle(client);
    }
    assert!(owner.close().is_settled());
}

#[test]
fn a_dropped_claim_and_submission_are_reclaimed_after_the_gpu_is_done() {
    in_own_process!();
    // One submission per claim, so that the second one needs the first to be seen finished.
    let Some((owner, log)) = open(bounded_policy(QUOTA, 8, 1)) else {
        return;
    };
    let client = attach(&owner, 1, 1);
    let worker = worker(&client);
    let dropped = client.admit(&request(4096)).expect("fits");
    let subject = support::claim_subject(dropped.info());
    let submission = client
        .submit(&dropped, |recording| {
            worker.work.record(recording, 21);
            Ok(())
        })
        .expect("submits");
    drop(submission);
    drop(dropped);
    let end = Instant::now() + MAX_WAIT;
    while owner.counters().reclaimed == 0 {
        assert!(Instant::now() < end, "not reclaimed");
        assert_eq!(owner.usage().abandoned_claims, 1);
        owner.poll().expect("healthy");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(worker.work.holds(21), "reclaimed before the GPU was done");
    assert_eq!(
        log.count(OwnerEvent::ClaimReclaimed {
            subject,
            released_bytes: 4096
        }),
        1
    );
    // A dropped submission alone blocks nobody for ever either: nobody asks for it, and it clears.
    for value in [22, 23, 24] {
        let end = Instant::now() + MAX_WAIT;
        loop {
            match client.submit(&worker.claim, |recording| {
                worker.work.record(recording, value);
                Ok(())
            }) {
                Ok(_) => break,
                Err(SubmitRefusal::NotAuthorized(AuthorizeRefusal::InFlightLimit { .. })) => {
                    assert!(Instant::now() < end, "stays full");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(other) => panic!("{other:?}"),
            }
        }
    }
    assert_eq!(owner.probe(MAX_WAIT), Ok(DeviceHealth::Idle));
    assert!(worker.work.holds(24));
    worker.settle(&client);
    assert!(owner.close().is_settled());
}

#[test]
fn a_leased_device_outlives_the_close_of_its_owner() {
    in_own_process!();
    let Some((owner, log)) = open(policy(QUOTA)) else {
        return;
    };
    let client = attach(&owner, 1, 1);
    let claim = client.admit(&request(16)).expect("fits");
    let lease = client.lease(&claim).expect("authorized");
    assert_eq!((lease.generation(), lease.claim()), (1, claim.id()));
    let handles = lease.handles().expect("may use its device").clone();
    assert!(handles.get_instance_proc_addr != 0 && handles.instance != 0);
    assert!(handles.physical_device != 0 && handles.device != 0);
    assert!(handles.features.contains(&"dynamicRendering"));
    let canceled = Settlement::clean(SettleOutcome::Canceled);
    assert_eq!(
        client.settle(&claim, canceled),
        Err(SettleRefusal::LeaseOutstanding { leases: 1 })
    );
    let report = owner.close();
    assert_eq!(
        (report.device, report.leases),
        (DeviceFate::Held { holders: 1 }, 1)
    );
    assert!(!report.is_settled());
    assert_eq!(
        log.count(OwnerEvent::DeviceRetainedAtClose {
            generation: 1,
            holders: 1
        }),
        1
    );
    // The leased device is still the process's one device.
    assert_eq!(
        GpuOwner::open(policy(1), Arc::new(NullDiagnostics)).err(),
        Some(Unavailable::OwnerAlreadyOpen)
    );
    // Its holder is told on its next call, and can still clean up.
    assert_eq!(
        lease.handles().err(),
        Some(AuthorizeRefusal::DeviceUnavailable)
    );
    assert_eq!(lease.handles_to_release(), &handles);
    let ended = OwnerEvent::RetainedDeviceDestroyed {
        generation: 1,
        resolved: 0,
    };
    assert_eq!(log.count(ended), 0);
    drop(lease);
    assert_eq!(log.count(ended), 1);
    assert!(client.settle(&claim, canceled).is_ok());
    let Some((again, _)) = open(policy(1)) else {
        panic!("the same device opens again")
    };
    assert!(again.close().is_settled());
}

#[test]
fn a_close_drains_the_queue_and_another_owner_knows_nothing_of_it() {
    in_own_process!();
    let Some((first, _)) = open(policy(QUOTA)) else {
        return;
    };
    let client = attach(&first, 1, 1);
    let worker = worker(&client);
    let other = attach(&first, 1, 2);
    let submission = client
        .submit(&worker.claim, |recording| {
            worker.work.record(recording, 77);
            Ok(())
        })
        .expect("submits");
    assert_eq!(other.observe(&submission), Err(SubmissionRefusal::Unknown));
    assert_eq!(
        other.lease(&worker.claim).err(),
        Some(AuthorizeRefusal::Unknown)
    );
    // Closing drains the queue, so the submission ends as completed and not as lost.
    let report = first.close();
    assert_eq!((report.in_flight, report.open_claims), (0, 1));
    assert_eq!(report.device, DeviceFate::Held { holders: 1 });
    assert_eq!(submission.state(), COMPLETED);
    assert!(worker.work.holds(77), "drained before the GPU was done");
    assert_eq!(client.observe(&submission), Ok(COMPLETED));
    let claim = worker.let_go(&client);
    let done = Settlement::clean(SettleOutcome::Completed);
    let Some((second, _)) = open(policy(QUOTA)) else {
        panic!("the same device opens again")
    };
    let stranger = attach(&second, 1, 1);
    assert_eq!(
        stranger.observe(&submission),
        Err(SubmissionRefusal::Unknown)
    );
    assert_eq!(
        stranger.lease(&claim).err(),
        Some(AuthorizeRefusal::Unknown)
    );
    assert_eq!(
        stranger.settle(&claim, done),
        Err(SettleRefusal::StaleClaim)
    );
    assert!(client.settle(&claim, done).is_ok());
    assert!(second.close().is_settled());
}

/// The Direct3D mapping driver alone, where it is installed, is refused live and not only by selection from facts. Not
/// in an ordinary run: that driver creates Direct3D devices, whose shader cache then has to be removed (see
/// `support/gpu_env.rs`).
#[test]
#[ignore = "loads the Direct3D mapping driver on purpose; run with --ignored"]
fn the_layered_driver_alone_is_refused() {
    in_own_process!(&[(ONLY_DRIVERS, DOZEN)]);
    match GpuOwner::open(policy(1), Arc::new(NullDiagnostics)) {
        Ok(owner) => panic!("opened {:?}", owner.identity()),
        Err(reason @ (Unavailable::LayeredDriverRefused | Unavailable::ApiBelowBaseline)) => {
            println!("HSK_GPU_LAYERED refused={}", reason.key());
        }
        Err(reason @ (Unavailable::InstanceRefused | Unavailable::NoPhysicalDevice)) => {
            println!("HSK_GPU_SKIP no layered driver: {}", reason.key());
        }
        Err(reason) => panic!("{}", reason.key()),
    }
}

/// Windows looks beside the executable before it looks in the system directory, unless it is told not to. A file there
/// that is no library makes the difference visible: it is either never tried, or no loader is found.
#[cfg(windows)]
#[test]
fn a_vulkan_library_beside_the_executable_is_never_tried() {
    const CONTENT: &[u8] = b"not a library";
    struct Planted(std::path::PathBuf);
    impl Drop for Planted {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    in_own_process!();
    let path = std::env::current_exe()
        .expect("this executable")
        .with_file_name("vulkan-1.dll");
    // Nobody's library is overwritten; an earlier run of this test may have been killed.
    let free = !path.exists() || std::fs::read(&path).is_ok_and(|bytes| bytes == CONTENT);
    assert!(free, "not from this test: {}", path.display());
    std::fs::write(&path, CONTENT).expect("the build directory is writable");
    let planted = Planted(path);
    let opened = GpuOwner::open(policy(1), Arc::new(NullDiagnostics));
    drop(planted);
    match opened {
        Ok(owner) => assert!(owner.close().is_settled()),
        // Without the file there is none either, and the test skips or fails as the others do.
        Err(Unavailable::LoaderMissing) => {
            let found = open(policy(1));
            assert!(found.is_none(), "the file beside the executable was tried");
        }
        Err(_) => {
            assert!(open(policy(1)).is_none());
        }
    }
}
