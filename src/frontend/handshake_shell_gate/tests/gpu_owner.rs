use handshake_vulkan_renderer::{
    AuthorizationProvenance, ClaimDisposition, ClaimRequest, ClientId, DeviceClass, DeviceFate,
    DeviceIdentity, GpuOwner, ModuleId, NullDiagnostics, OperationId, OperationKind,
    PolicyRevision, QuotaPolicy, SettleOutcome, Settlement, Unavailable, WorkObserved,
};
use serde_json::json;
use std::sync::Arc;

#[test]
#[ignore = "requires approved Vulkan hardware and private-desktop preflight"]
fn owner_admits_and_settles_one_offscreen_claim() {
    let policy = QuotaPolicy::Configured {
        revision: PolicyRevision(7),
        limit_bytes: 1,
        max_claims: 1,
        max_in_flight_per_claim: 1,
    };
    let owner = GpuOwner::open(policy, Arc::new(NullDiagnostics)).expect("open the Vulkan owner");
    let device: DeviceIdentity = owner.identity();
    assert!(!matches!(
        device.class,
        DeviceClass::Cpu | DeviceClass::Other
    ));
    let binding = owner.device().expect("the owner has a live device");
    assert_eq!(binding.key, device.key);
    assert!(!binding.lost);

    let client = owner
        .attach_client(ModuleId(1), ClientId(1))
        .expect("attach the gate client");
    let request = ClaimRequest {
        operation: OperationKind::Render,
        operation_id: OperationId(77),
        reserve_bytes: 1,
        provenance: AuthorizationProvenance([9; 32]),
    };
    let claim = client.admit(&request).expect("admit one render claim");
    let admitted = claim.info();
    assert_eq!(admitted.device, device.key);
    assert_eq!(admitted.generation, binding.generation);
    assert_eq!(admitted.operation, request.operation);
    assert_eq!(admitted.operation_id, request.operation_id);
    assert_eq!(admitted.reserved_bytes, request.reserve_bytes);

    let duplicate = GpuOwner::open(policy, Arc::new(NullDiagnostics))
        .err()
        .expect("the second owner must be refused");
    assert_eq!(duplicate, Unavailable::OwnerAlreadyOpen);

    let settlement = Settlement::clean(SettleOutcome::NoEffect);
    let settled = client
        .settle(&claim, settlement)
        .expect("settle the unsubmitted claim");
    assert_eq!(settled.claim, admitted);
    assert_eq!(settled.settlement, settlement);
    assert_eq!(settled.observed, WorkObserved::default());
    assert_eq!(settled.disposition, ClaimDisposition::Closed);
    assert_eq!(settled.released_bytes, 1);
    let shutdown = owner.close();
    assert!(
        shutdown.is_settled(),
        "unexpected shutdown state {shutdown:?}"
    );
    assert_eq!(shutdown.device, DeviceFate::Destroyed);

    let proof = json!({
        "device": {
            "vendor_id": device.key.vendor_id,
            "device_id": device.key.device_id,
            "class": device.class.key(),
            "api_version": device.api_version,
            "driver_id": device.driver_id,
            "driver_version": device.driver_version,
            "queue_family": device.queue_family,
            "generation": binding.generation,
        },
        "claim": {
            "id": admitted.id.get(),
            "operation": admitted.operation.key(),
            "reserved_bytes": admitted.reserved_bytes,
        },
        "duplicate_owner": format!("{duplicate:?}"),
        "settlement": format!("{:?}", settled.settlement.outcome),
        "released_bytes": settled.released_bytes,
        "shutdown": format!("{:?}", shutdown.device),
    });
    println!("S2_GPU_OWNER {proof}");
}
