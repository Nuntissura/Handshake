//! AC222-3, AC222-4, AC222-5: one root, one live generation, and who GPU work belongs to after its end. A process
//! has one root, so this file is one check.

use std::path::Path;
use std::sync::Arc;

use handshake_kernel_authority::{
    Attribution, Denial, IssueRefusal, ProcessRoot, RegistryRefusal,
};
use handshake_vulkan_renderer::{
    AuthorizationProvenance, ClaimLedger, ClaimRequest, ClientId, DeviceKey,
    ModuleId, NullDiagnostics, OperationId, OperationKind, PolicyRevision, QuotaPolicy,
    SettleOutcome, Settlement,
};

const PRODUCT_REGISTRY: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/capability_registry.json");

#[test]
fn only_the_live_generation_of_the_one_root_stands() {
    let mut root = ProcessRoot::claim().unwrap();
    assert_eq!(ProcessRoot::claim().unwrap_err(), IssueRefusal::RootClaimed);

    // The attribution is the process and the generation, as the operating system tells them, and nothing else.
    let first = root.begin_generation();
    let Attribution {
        process_id,
        process_birth_100ns,
        shell_generation,
    } = first.standing().unwrap();
    assert_eq!(process_id, std::process::id());
    assert_eq!(
        process_birth_100ns,
        handshake_runtime_instance::process_creation_time_100ns(process_id).unwrap()
    );
    assert_eq!(shell_generation, 1);

    // A replaced generation is a stale handle: denied, also when it is used again or retired later.
    let second = root.begin_generation();
    assert_eq!(second.standing().unwrap().shell_generation, 2);
    assert_eq!(first.standing(), Err(Denial::Replaced));
    first.retire();
    assert_eq!(first.standing(), Err(Denial::Replaced));
    assert_eq!(
        first.arm(Path::new(PRODUCT_REGISTRY)).unwrap_err(),
        IssueRefusal::Generation(Denial::Replaced)
    );
    assert!(second.standing().is_ok(), "the stale handle ended the live one");

    // No registry was published, so nothing is issued, whatever file the caller names.
    assert_eq!(
        second.arm(Path::new(PRODUCT_REGISTRY)).unwrap_err(),
        IssueRefusal::Registry(RegistryRefusal::Unpublished)
    );

    // Work in flight at a revocation stays with the GPU owner, which alone settles it.
    let ledger = ClaimLedger::new(
        QuotaPolicy::Configured {
            revision: PolicyRevision(1),
            limit_bytes: 1024,
            max_claims: 2,
            max_in_flight_per_claim: 2,
        },
        Arc::new(NullDiagnostics),
    );
    let device = ledger.bind_device(DeviceKey {
        vendor_id: 1,
        device_id: 1,
        device_uuid: [1; 16],
    });
    let client = ledger.attach(ModuleId(214), ClientId(1)).unwrap();
    let third = root.begin_generation();
    third.standing().unwrap();
    let claim = client
        .admit(&ClaimRequest {
            operation: OperationKind::Display,
            operation_id: OperationId(1),
            reserve_bytes: 512,
            provenance: AuthorizationProvenance([0; 32]),
        })
        .unwrap();
    let submission = client.begin_submission(&claim).unwrap();
    let before = ledger.usage();

    // Revoked from elsewhere while the shell runs: nothing new is admitted from then on.
    let revoker = third.revoker();
    std::thread::spawn({
        let revoker = revoker.clone();
        move || revoker.revoke()
    })
    .join()
    .unwrap();
    assert_eq!(third.standing(), Err(Denial::Revoked));
    assert_eq!(ledger.usage(), before, "the revocation touched the owner's work");
    assert_eq!((before.in_flight, before.reserved_bytes), (1, 512));

    let settlement = Settlement::clean(SettleOutcome::Completed);
    assert!(client.settle(&claim, settlement).is_err(), "settled in flight");
    assert_eq!(ledger.resolve_through(device, submission.sequence()), 1);
    client.settle(&claim, settlement).unwrap();
    assert_eq!(ledger.usage().charged_bytes, 0);

    // A revoker reaches only its own generation, and the first reason of an end stays.
    let fourth = root.begin_generation();
    revoker.revoke();
    fourth.standing().unwrap();
    fourth.retire();
    fourth.revoker().revoke();
    assert_eq!(fourth.standing(), Err(Denial::Retired));
    assert_eq!(third.standing(), Err(Denial::Revoked));

    // The end of the root is the shutdown, and the process gets no second root.
    let last = root.begin_generation();
    drop(root);
    assert_eq!(last.standing(), Err(Denial::ShutDown));
    assert_eq!(ProcessRoot::claim().unwrap_err(), IssueRefusal::RootClaimed);
}
