//! `cli-bridge-sleep-fixture`: test-only child for the official CLI bridge timeout proofs.
//!
//! The live-spawner timeout tests need a real, non-interpreter executable that outlives a
//! one-second timeout inside the attached AppContainer sandbox, so that only the bridge's
//! timeout kill can end it. `cmd` is refused as a generic interpreter and `ping.exe` exits 1
//! inside the sandbox. Copying the ~400 MB test executable works, but its attached spawn took
//! ~3.5 s plus ~0.27 s per identity hash, leaving the 5 s timeout bound no margin.
//!
//! Dependency-free and side-effect-free: ignores its arguments, reads no input, writes nothing,
//! opens no files or sockets, sleeps 30 s and exits 0 so a leaked fixture cannot live forever.
//! Built only with the `test-utils` feature.

fn main() {
    std::thread::sleep(std::time::Duration::from_secs(30));
}
