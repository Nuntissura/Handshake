//! The gate's program, started by `tests/gate.rs` on a hidden desktop, in one of several runs. It prints one `CHECK`
//! line for each thing it looked at, and goes on after a failure. `operator-ime` is for a person, on their own desktop.
//!
//! `shell-gate <run> NAME=value...`: each pair is put into its environment first.

mod client;
mod corpus;
mod page;
mod picture;
mod scroll;
mod shell;
mod typed;
mod windows_run;

use windows_sys::Win32::System::StationsAndDesktops::{GetThreadDesktop, GetUserObjectInformationW, UOI_NAME};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

/// Say what was looked at for a criterion, whether it is as it should be, and the numbers.
pub fn check(criterion: u32, good: bool, what: &str, numbers: impl std::fmt::Display) {
    let state = if good { "PASS" } else { "FAIL" };
    println!("CHECK\tAC213-{criterion}\t{state}\t{what}\t{}", numbers.to_string().replace(['\n', '\r', '\t'], " "));
}

/// Something for the result file that is no check.
pub fn fact(name: &str, value: impl std::fmt::Display) {
    println!("FACT\t{name}\t{}", value.to_string().replace(['\n', '\r', '\t'], " "));
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

pub fn setting(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is missing"))
}

fn desktop() -> String {
    let mut name = [0u16; 128];
    // SAFETY: the calling thread's desktop, and a buffer of the size given.
    unsafe {
        GetUserObjectInformationW(
            GetThreadDesktop(GetCurrentThreadId()),
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            std::ptr::null_mut(),
        )
    };
    String::from_utf16_lossy(&name).trim_end_matches('\0').to_owned()
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let run = arguments.next().unwrap_or_default();
    for (name, value) in arguments.filter_map(|pair| pair.split_once('=').map(|(a, b)| (a.to_owned(), b.to_owned()))) {
        std::env::set_var(name, value);
    }
    if run == "operator-ime" {
        return typed::run();
    }
    // Never on the Operator's desktop.
    assert!(desktop().starts_with("hsk_shell_gate"), "only the checks start this, on a hidden desktop");
    match run.as_str() {
        "scroll" => scroll::run(),
        "windows" => windows_run::run(),
        "shell" => shell::run(),
        "client" => client::run(),
        other => panic!("no run named {other:?}"),
    }
    println!("DONE {run}");
}
