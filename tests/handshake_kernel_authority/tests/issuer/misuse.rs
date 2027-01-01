//! AC222-1, AC222-3: outside the issuer no authority can be cloned, copied, defaulted, serialized, read back or built.

use std::collections::BTreeSet;
use std::process::Command;

type Errors = BTreeSet<(usize, String)>;

/// The errors the source marks, and those the compiler gives with its messages.
fn compile(program: &str, source: &str) -> (Errors, Errors, String) {
    let marked = source
        .lines()
        .enumerate()
        .filter_map(|(at, line)| Some((at + 1, line.split_once("// refused: ")?.1.to_owned())))
        .collect();
    let output = Command::new(env!("CARGO"))
        .args(["check", "--locked", "--offline", "--features", "misuse", "--bin", program])
        .args(["--message-format", "short", "--manifest-path"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .output()
        .unwrap();
    let messages = String::from_utf8_lossy(&output.stderr).into_owned();
    // A line reads `src\misuse.rs:7:21: error[E0599]: ...`.
    let given = messages
        .lines()
        .filter_map(|line| {
            let (place, error) = line.split_once(": error[")?;
            let at = place.split(".rs:").nth(1)?.split(':').next()?;
            Some((at.parse().ok()?, error.split(']').next()?.to_owned()))
        })
        .collect();
    (marked, given, messages)
}

#[test]
fn the_compiler_refuses_each_misuse_for_its_own_reason() {
    let misuse = compile("misuse", include_str!("../../src/misuse.rs"));
    let construct = compile("construct", include_str!("../../src/construct.rs"));
    assert!(!misuse.0.is_empty() && !construct.0.is_empty());
    assert!(
        misuse.0 == misuse.1 && construct.0 == construct.1,
        "{misuse:#?}\n{construct:#?}"
    );
}
