//! CX-GIT-003: tearing down a fixture-owned backend leaves none of its entries in the OS vault.
#![cfg(windows)]

mod backend_proof_support;

#[test]
fn owned_backend_teardown_leaves_no_vault_entry() {
    let mut backend = backend_proof_support::require_owned_backend();
    let installation = backend
        .owned_vault_installation()
        .expect("this proof needs a fixture-owned backend, not an attached one");
    let written = installation.targets().expect("read the vault");
    assert!(
        written
            .iter()
            .any(|target| target.contains("handshake-member-enrollment-recipient-")),
        "backend startup writes the enrollment recipient key: {written:?}"
    );
    assert!(
        !written
            .iter()
            .any(|target| target.contains("handshake-local-accounts-")),
        "the fixture login writes no session key: {written:?}"
    );

    backend.assert_cleanup();
    let left = installation.targets().expect("read the vault again");
    assert!(
        left.is_empty(),
        "the torn-down backend left entries: {left:?}"
    );
}
