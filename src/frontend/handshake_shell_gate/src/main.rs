use serde_json::{Value, json};
use std::env;
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

const CHECK_IDS: [&str; 11] = [
    "AC213-1", "AC213-2", "AC213-3", "AC213-4", "AC213-5", "AC213-6", "AC213-7", "AC213-8",
    "AC213-9", "AC213-10", "AC213-11",
];

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let (Some(flag), Some(path), None) = (args.next(), args.next(), args.next()) else {
        return usage_error();
    };
    if flag.as_os_str() != OsStr::new("--receipt")
        || path.is_empty()
        || path.to_string_lossy().starts_with('-')
    {
        return usage_error();
    }

    match write_receipt(Path::new(&path)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("shell-gate: could not write receipt: {error}");
            ExitCode::FAILURE
        }
    }
}

fn usage_error() -> ExitCode {
    eprintln!("Usage: shell-gate --receipt <path>");
    ExitCode::from(2)
}

fn write_receipt(path: &Path) -> io::Result<()> {
    let mut content = serde_json::to_vec_pretty(&receipt()).map_err(io::Error::other)?;
    content.push(b'\n');
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(&content)?;
    file.sync_all()
}

fn receipt() -> Value {
    let (process_machine, native_machine) = machine_codes();
    let checks = CHECK_IDS.map(|id| json!({ "id": id, "status": "NOT_RUN" }));

    json!({
        "schema_version": 1,
        "machine": {
            "os": env::consts::OS,
            "build_arch": env::consts::ARCH,
            "native_arch": native_machine.and_then(machine_arch),
            "native_machine_code": native_machine,
            "process_machine_code": process_machine,
        },
        "package_revisions": {
            "name": env!("CARGO_PKG_NAME"),
            "version": env!("CARGO_PKG_VERSION"),
            "cargo_lock": include_str!("../Cargo.lock"),
        },
        "checks": checks,
    })
}

fn machine_arch(machine: u16) -> Option<&'static str> {
    match machine {
        0x014c => Some("x86"),
        0x01c4 => Some("arm"),
        0x8664 => Some("x86_64"),
        0xaa64 => Some("aarch64"),
        _ => None,
    }
}

#[cfg(windows)]
fn machine_codes() -> (Option<u16>, Option<u16>) {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn IsWow64Process2(process: *mut c_void, guest: *mut u16, native: *mut u16) -> i32;
    }

    let mut process = 0u16;
    let mut native = 0u16;
    // The current-process pseudo-handle stays valid, and both output pointers
    // refer to writable USHORTs for the duration of the call.
    if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } == 0 {
        return (None, None);
    }
    (Some(process), Some(native))
}

#[cfg(not(windows))]
fn machine_codes() -> (Option<u16>, Option<u16>) {
    (None, None)
}
