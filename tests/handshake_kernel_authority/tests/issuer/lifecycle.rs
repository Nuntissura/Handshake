//! AC222-3, AC222-4: one root and one live generation. A process has one root, so this file is one check. What a
//! revocation does to GPU work (AC222-5) is checked in the running shell: `tests/handshake_shell`, run `revoked`.

use std::path::Path;

use handshake_kernel_authority::{
    Attribution, Denial, IssueRefusal, ProcessRoot, RegistryRefusal,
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

    // Only the published registry arms: one byte more is another version, with the same entry in it.
    let changed = Path::new(env!("CARGO_TARGET_TMPDIR")).join("changed_registry.json");
    let mut bytes = std::fs::read(PRODUCT_REGISTRY).unwrap();
    bytes.push(b'\n');
    std::fs::write(&changed, bytes).unwrap();
    assert_eq!(
        second.arm(&changed).unwrap_err(),
        IssueRefusal::Registry(RegistryRefusal::VersionMismatch)
    );
    let armed = root.begin_generation().arm(Path::new(PRODUCT_REGISTRY)).unwrap();
    armed.admit().unwrap();

    let third = root.begin_generation();
    third.standing().unwrap();
    // Revoked from elsewhere while the shell runs: nothing new is admitted from then on.
    let revoker = third.revoker();
    std::thread::spawn({
        let revoker = revoker.clone();
        move || revoker.revoke()
    })
    .join()
    .unwrap();
    assert_eq!(third.standing(), Err(Denial::Revoked));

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
