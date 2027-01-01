//! AC222-2: each way the registry can differ has its own refusal. The registries here are made in the test's own
//! folder, from the product's file; none of them is a published one.

use std::path::Path;

use handshake_kernel_authority::{verify_registry, RegistryRefusal as R, CAPABILITY};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const PRODUCT_REGISTRY: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/capability_registry.json");

/// The product's entries without the shell's own, plus `added`.
fn with_entries(added: &[Value]) -> Vec<u8> {
    let mut registry: Value =
        serde_json::from_slice(&std::fs::read(PRODUCT_REGISTRY).unwrap()).unwrap();
    let entries = registry["entries"].as_array_mut().unwrap();
    entries.retain(|entry| entry["capability_id"] != CAPABILITY);
    entries.extend_from_slice(added);
    serde_json::to_vec_pretty(&registry).unwrap()
}

/// The entry as NATIVE-RENDER-REG-001 words it, with one field changed.
fn entry(field: &str, value: Value) -> Value {
    let mut entry = json!({
        "capability_id": CAPABILITY,
        "kind": "runtime",
        "section_ref": "11.1",
        "required_capabilities": [],
        "default_governance_mode": "gov_standard",
        "risk_class": "high",
    });
    entry[field] = value;
    entry
}

#[test]
fn only_the_exact_entry_in_the_named_version_passes_the_file_check() {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let exact = entry("kind", json!("runtime"));
    let exact_version = format!("{:x}", Sha256::digest(with_entries(&[exact.clone()])));
    let mut wrong = Vec::new();
    let mut expect = |case: &str, verdict: Result<(), R>, expected: Result<(), R>| {
        if verdict != expected {
            wrong.push(format!("{case}: {verdict:?}, not {expected:?}"));
        }
    };

    expect("no file", verify_registry(&folder.join("no_such.json"), ""), Err(R::Missing));
    expect("a folder", verify_registry(folder, ""), Err(R::Unreadable));

    let path = folder.join("registry.json");
    for (case, bytes, expected) in [
        ("exact", with_entries(&[exact.clone()]), Ok(())),
        ("text", CAPABILITY.into(), Err(R::Malformed)),
        ("no entries", b"{}".to_vec(), Err(R::Malformed)),
        ("no entry", with_entries(&[]), Err(R::EntryMissing)),
        (
            "near name",
            with_entries(&[entry("capability_id", json!("device.gpu.shell:window"))]),
            Err(R::EntryMissing),
        ),
        ("twice", with_entries(&[exact.clone(), exact]), Err(R::EntryAltered)),
        ("kind", with_entries(&[entry("kind", json!("surface"))]), Err(R::EntryAltered)),
        ("section", with_entries(&[entry("section_ref", json!("11.9"))]), Err(R::EntryAltered)),
        (
            "requirements",
            with_entries(&[entry("required_capabilities", json!(["device"]))]),
            Err(R::EntryAltered),
        ),
        (
            "mode",
            with_entries(&[entry("default_governance_mode", Value::Null)]),
            Err(R::EntryAltered),
        ),
        ("risk", with_entries(&[entry("risk_class", json!("low"))]), Err(R::EntryAltered)),
    ] {
        std::fs::write(&path, &bytes).unwrap();
        expect(case, verify_registry(&path, &format!("{:x}", Sha256::digest(&bytes))), expected);
        if expected.is_err() {
            let other = verify_registry(&path, &exact_version);
            expect(&format!("{case}, other version"), other, Err(R::VersionMismatch));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
