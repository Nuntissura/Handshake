//! The program the checks start on a hidden desktop: the shell as a test binary, in one of several runs. It prints one
//! `FAIL` line for each thing that is not as it should be, goes on, and ends with `DONE`.
//!
//! `shell_host <run> NAME=value...`: each pair is put into its environment first.

mod clip;
mod program;
mod revoked;
mod rules;
mod screen;

use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::System::StationsAndDesktops::{GetThreadDesktop, GetUserObjectInformationW, UOI_NAME};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

static FAILED: AtomicBool = AtomicBool::new(false);

/// Say what is wrong and go on.
pub fn check(good: bool, what: impl FnOnce() -> String) {
    if !good {
        FAILED.store(true, Ordering::SeqCst);
        println!("FAIL {}", what());
    }
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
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
    let run = arguments.next().expect("a run");
    for (name, value) in arguments.filter_map(|pair| pair.split_once('=').map(|(a, b)| (a.to_owned(), b.to_owned()))) {
        std::env::set_var(name, value);
    }
    // Never on the Operator's desktop.
    assert!(desktop().starts_with("hsk_shell_checks"), "only the checks start this, on a hidden desktop");
    let code = match run.as_str() {
        "rules" => rules::run(),
        "revoked" => revoked::run(),
        _ => program::run(&run),
    };
    println!("DONE");
    std::process::exit(if FAILED.load(Ordering::SeqCst) { 99 } else { code });
}
