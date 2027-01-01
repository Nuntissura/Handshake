//! Starts the gate's program in its runs, each on a hidden desktop of its own, and writes one result file. Every check
//! is made, whatever the others came to.

#[path = "gate/closure.rs"]
mod closure;

use std::collections::BTreeMap;
use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use windows_sys::Win32::Foundation::{CloseHandle, SetHandleInformation, GENERIC_ALL, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0};
use windows_sys::Win32::System::StationsAndDesktops::CreateDesktopW;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetExitCodeProcess, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOW,
};

/// One thing that was looked at: criterion, whether it is good, what, and the numbers.
pub struct Part(pub u32, pub bool, pub String, pub String);

/// What the checks of `tests/handshake_shell` already show on the real shell program.
const COUNTED: [(u32, &str); 3] = [
    (8, "device loss, repeated loss and no driver: typed outcome, redraw on a new device, no fallback, claims settled"),
    (9, "a blocked UI thread is recorded as a freeze by the watcher, and the program recovers"),
    (4, "windows opened, resized, minimised, restored and closed without ever being active"),
];

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Run `name` on a desktop of its own. `validated`: with the Vulkan validation layer. Gives its output and its end.
fn run(folder: &Path, name: &str, validated: bool, seconds: u32) -> (String, Option<u32>) {
    let dir = folder.join(name);
    std::fs::create_dir_all(dir.join("survivors")).expect("the run's folder");
    let text = |path: PathBuf| path.display().to_string();
    let mut pairs = vec![
        ("HSK_DIR", text(dir.clone())),
        ("HANDSHAKE_HOST_SCOPE_ID", format!("shell-gate-{}", std::process::id())),
        ("HANDSHAKE_PALMISTRY_EXE", env!("CARGO_BIN_EXE_palmistry").to_owned()),
        ("HANDSHAKE_PALMISTRY_SURVIVOR_DIR", text(dir.join("survivors"))),
    ];
    if validated {
        let settings = format!(
            "khronos_validation.debug_action = VK_DBG_LAYER_ACTION_LOG_MSG\nkhronos_validation.log_filename = {}\n\
             khronos_validation.report_flags = error,info\n",
            dir.join("validation.txt").display()
        );
        std::fs::write(dir.join("vk_layer_settings.txt"), settings).expect("the layer's settings");
        pairs.push(("VK_INSTANCE_LAYERS", "VK_LAYER_KHRONOS_validation".to_owned()));
        pairs.push(("VK_LAYER_SETTINGS_PATH", text(dir.join("vk_layer_settings.txt"))));
    }
    let mut line = format!("\"{}\" {name}", env!("CARGO_BIN_EXE_shell-gate"));
    for (setting, value) in pairs {
        line += &format!(" \"{setting}={value}\"");
    }
    let output = File::create(dir.join("output.txt")).expect("the run's output");
    let desktop = wide(&format!("hsk_shell_gate_{}_{name}", std::process::id()));
    let (mut line, mut on, mut code) = (wide(&line), desktop.clone(), 0);
    // SAFETY: every pointer outlives its call; the handles are this process's. Nobody switches to the desktop.
    let ended = unsafe {
        let made = CreateDesktopW(desktop.as_ptr(), std::ptr::null(), std::ptr::null(), 0, GENERIC_ALL, std::ptr::null());
        assert!(!made.is_null(), "no hidden desktop: {}", std::io::Error::last_os_error());
        let handle = output.as_raw_handle();
        SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
        let mut start: STARTUPINFOW = std::mem::zeroed();
        start.cb = size_of::<STARTUPINFOW>() as u32;
        start.lpDesktop = on.as_mut_ptr();
        start.dwFlags = STARTF_USESTDHANDLES;
        (start.hStdOutput, start.hStdError) = (handle, handle);
        let mut process: PROCESS_INFORMATION = std::mem::zeroed();
        let none = std::ptr::null();
        let started = CreateProcessW(
            none, line.as_mut_ptr(), none.cast(), none.cast(), 1, CREATE_NO_WINDOW, none.cast(), none, &start, &mut process,
        );
        assert!(started != 0, "not started: {}", std::io::Error::last_os_error());
        let by_itself = WaitForSingleObject(process.hProcess, seconds * 1000) == WAIT_OBJECT_0;
        if by_itself {
            GetExitCodeProcess(process.hProcess, &mut code);
        } else {
            TerminateProcess(process.hProcess, 1);
            WaitForSingleObject(process.hProcess, 10_000);
        }
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
        by_itself.then_some(code)
    };
    (String::from_utf8_lossy(&std::fs::read(dir.join("output.txt")).unwrap_or_default()).into_owned(), ended)
}

/// The run's own checks and facts, whether it came to its end, and what the validation layer said.
fn judged(folder: &Path, name: &str, criteria: &[u32], validated: bool, seconds: u32) -> (Vec<Part>, Vec<(String, String)>) {
    let (output, ended) = run(folder, name, validated, seconds);
    let (mut parts, mut facts) = (Vec::new(), Vec::new());
    for line in output.lines() {
        let fields: Vec<&str> = line.splitn(5, '\t').collect();
        match fields[..] {
            ["CHECK", id, state, what, numbers] => {
                let id = id.trim_start_matches("AC213-").parse().expect("a criterion");
                parts.push(Part(id, state == "PASS", what.to_owned(), numbers.to_owned()));
            }
            ["FACT", what, value] => facts.push((what.to_owned(), value.to_owned())),
            _ => {}
        }
    }
    let whole = ended == Some(0) && output.contains(&format!("DONE {name}"));
    let last: String = output.lines().rev().filter(|l| !l.starts_with("CHECK") && !l.starts_with("FACT")).take(6).collect();
    for criterion in criteria {
        parts.push(Part(*criterion, whole, format!("the run {name} came to its end"), if whole { String::new() } else { format!("{ended:?} {last}") }));
    }
    if validated {
        let said = std::fs::read_to_string(folder.join(name).join("validation.txt")).unwrap_or_default();
        let errors: Vec<&str> = said.lines().filter(|line| line.contains("Validation Error")).collect();
        let good = said.contains("Current Validation Enabled") && errors.is_empty();
        let first: String = errors.first().map_or(said.as_str(), |line| line).chars().take(700).collect();
        parts.push(Part(criteria[0], good, format!("{name}: the validation layer has no errors"), format!("{} errors {}", errors.len(), if good { "" } else { &first })));
    }
    (parts, facts)
}

fn registry(key: &str, name: &str) -> String {
    let asked = Command::new("reg").args(["query", key, "/v", name]).output().expect("the registry");
    let text = String::from_utf8_lossy(&asked.stdout).into_owned();
    let line = text.lines().map(str::trim).find(|line| line.starts_with(name)).unwrap_or_default();
    line.rsplit("    ").next().unwrap_or_default().to_owned()
}

#[test]
fn the_gate() {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("shell-gate-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("a folder for the runs");
    let mut parts = closure::parts();
    // Alone: nothing else may take the time it measures.
    let (found, mut facts) = judged(&folder, "scroll", &[3], false, 180);
    parts.extend(found);
    std::thread::scope(|scope| {
        let windows = scope.spawn(|| judged(&folder, "windows", &[2, 5, 7, 10], true, 400));
        let shell = scope.spawn(|| judged(&folder, "shell", &[4, 6, 9], true, 300));
        for run in [windows, shell] {
            let (found, more) = run.join().expect("the run's judgement");
            parts.extend(found);
            facts.extend(more);
        }
    });
    let version = r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let cpu = registry(r"HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0", "ProcessorNameString");
    let revision = registry(version, "UBR");
    let revision = u32::from_str_radix(revision.trim_start_matches("0x"), 16).unwrap_or(0);
    facts.push(("machine cpu".into(), cpu));
    facts.push(("machine windows build".into(), format!("{}.{revision}", registry(version, "CurrentBuild"))));
    let machine = facts.iter().filter(|(name, value)| name.starts_with("machine") && !value.is_empty()).count();
    parts.push(Part(11, machine >= 8, "processor, card, driver, Vulkan, Windows, monitor and scale are known".into(), machine.to_string()));

    let mut checks = BTreeMap::new();
    for id in 1..=11u32 {
        let of: Vec<&Part> = parts.iter().filter(|part| part.0 == id).collect();
        let counted: Vec<&str> = COUNTED.iter().filter(|c| c.0 == id).map(|c| c.1).collect();
        let status = match (of.is_empty(), of.iter().all(|part| part.1)) {
            (true, _) => "COUNTED",
            (_, true) => "PASS",
            _ => "FAIL",
        };
        let shown = of.iter().map(|p| json!({"what": p.2, "good": p.1, "numbers": p.3})).collect::<Vec<Value>>();
        checks.insert(format!("AC213-{id:02}"), json!({
            "status": status, "parts": shown, "counted_from_tests_handshake_shell": counted,
        }));
        println!("AC213-{id} {status}");
    }
    let facts: BTreeMap<String, String> = facts.into_iter().collect();
    let result = json!({"program": "shell-gate", "profile": "release (opt-level 3)", "runs": folder, "facts": facts, "checks": checks});
    let out = std::env::var_os("HSK_GATE_OUT").map_or(folder, PathBuf::from).join("shell-gate.json");
    std::fs::write(&out, serde_json::to_vec_pretty(&result).expect("JSON")).expect("the result file");
    println!("result: {}", out.display());
    let wrong: Vec<String> = parts.iter().filter(|p| !p.1).map(|p| format!("AC213-{} {}: {}", p.0, p.2, p.3)).collect();
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}
