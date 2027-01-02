//! What a started program finds in its environment. The values are made up.
#![cfg(windows)]

use handshake_program_environment::{command, Reader};

fn names_seen(reader: Reader, also: &[&str]) -> String {
    let program = format!("{}\\System32\\cmd.exe", std::env::var("SystemRoot").unwrap());
    let output = command(program, reader, also).unwrap().args(["/d", "/c", "set"]).output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).to_uppercase();
    // Names only: the rest belongs to the person at this computer.
    text.lines().filter_map(|line| line.split_once('=')).map(|(name, _)| format!("[{name}]")).collect()
}

#[test]
fn only_what_is_named_comes_from_the_backend_itself() {
    for name in ["HANDSHAKE_MADE_UP", "MADE_UP_KEY", "PROXY_MADE_UP", "PROXY_MADE_UP_TOO"] {
        std::env::set_var(name, "made-up");
    }
    for reader in [Reader::Person, Reader::Model] {
        let seen = names_seen(reader, &[]);
        assert!(["[PATH]", "[SYSTEMROOT]", "[USERPROFILE]", "[TEMP]"].iter().all(|name| seen.contains(name)), "{seen}");
        assert!(!seen.contains("MADE_UP"), "{reader:?}");
    }
    let seen = names_seen(Reader::Model, &["proxy_made*"]);
    assert!(seen.contains("[PROXY_MADE_UP]") && seen.contains("[PROXY_MADE_UP_TOO]"));
    assert!(!seen.contains("HANDSHAKE_") && !seen.contains("[MADE_UP_KEY]"));
    assert!(names_seen(Reader::Model, &["HANDSHAKE_MADE_UP"]).contains("[HANDSHAKE_MADE_UP]"));
}
