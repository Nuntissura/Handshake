//! The runs of the shell program, each with the real signed watcher.
//!
//! `full`: four windows through their life, read by an assistive tool, typed into, idle, frozen and closed. `hold`: runs
//! until it is killed. `panic`: crashes with two windows open. `lose`: runs while the Vulkan layer loses devices.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_shell::palmistry::{self, Started};
use handshake_shell::{
    run_program, Action, Argus, DetachedSpec, DeviceAuthority, EndAfter, ExitKind, ProgramConfig, ProgramOutcome,
    TestBinary, WatcherAck, WindowKind,
};
use handshake_shell_window::{LogicalSize, PhysicalPosition, Placement};
use mcp_wire::plain::PlainUi;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetForegroundWindow, GetWindowRect, IsIconic, PostMessageW, SendMessageTimeoutW, SetWindowPos,
    ShowWindowAsync, SMTO_NORMAL, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SW_SHOWMINNOACTIVE,
    SW_SHOWNOACTIVATE, WM_CLOSE, WM_DPICHANGED, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_NCACTIVATE, WM_NULL, WM_SETFOCUS,
};

use crate::screen::{Reader, Requests, Screen};
use crate::{check, wide};

const ROOT: &str = "hsk check root";
const CLOSED: &str = "hsk check closed pane";
const PANE: &str = "hsk check pane";
const SETTINGS: &str = "hsk check settings";
const FROZEN: &str = "hsk check frozen pane";
/// More frames than the steps before the idle time draw.
const FRAMES_BEFORE_FREEZE: u64 = 300;
const IDLE: Duration = Duration::from_secs(7);

fn open(kind: WindowKind, title: &str) -> Action {
    Action::Open(DetachedSpec::new(kind, title, LogicalSize::new(200.0, 120.0)).expect("a detached window"))
}

fn setting(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is missing"))
}

fn window(title: &str) -> HWND {
    // SAFETY: the title outlives the call.
    unsafe { FindWindowW(std::ptr::null(), wide(title).as_ptr()) }
}

fn wait(what: &str, limit: Duration, done: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > limit {
            check(false, || format!("timed out: {what}"));
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn pause(millis: u64) {
    std::thread::sleep(Duration::from_millis(millis));
}

/// A counter of the Vulkan layer.
fn layer(counter: &std::ffi::CStr) -> u64 {
    // SAFETY: the layer is loaded while the shell has a device, and its counters take nothing and give a u64.
    unsafe {
        let module = GetModuleHandleW(wide("vulkan_layer.dll").as_ptr());
        let counter = GetProcAddress(module, counter.as_ptr().cast()).expect("the Vulkan layer is not loaded");
        std::mem::transmute::<unsafe extern "system" fn() -> isize, extern "system" fn() -> u64>(counter)()
    }
}

fn resize(window: HWND, width: i32, height: i32) {
    let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    // SAFETY: a window of this process.
    unsafe { SetWindowPos(window, std::ptr::null_mut(), 0, 0, width, height, flags) };
}

/// Draw: each new size needs a frame.
fn keep_drawing(until: impl Fn() -> bool) {
    let root = window(ROOT);
    let start = Instant::now();
    for turn in 0.. {
        if until() || start.elapsed() > Duration::from_secs(40) {
            return;
        }
        resize(root, 400 + turn % 2 * 20, 300);
        pause(20);
    }
}

fn freeze_records() -> usize {
    std::fs::read_dir(setting("HANDSHAKE_PALMISTRY_SURVIVOR_DIR"))
        .expect("the records' folder")
        .flatten()
        .filter(|entry| std::fs::read_to_string(entry.path()).is_ok_and(|text| text.contains("\"Freeze\"")))
        .count()
}

/// The window of the crash handler: what the operating system calls on a crash, put back at once.
fn crash_handler() -> usize {
    // SAFETY: nothing crashes between the two calls.
    unsafe {
        let now = SetUnhandledExceptionFilter(None);
        SetUnhandledExceptionFilter(now);
        now.map_or(0, |handler| handler as usize)
    }
}

/// Everything that happens to the windows of the `full` run, from another thread, as another program would do it.
fn drive(requests: &Requests, blocked: &AtomicBool, release: &AtomicBool) {
    let second = Duration::from_secs(1);
    let all = [ROOT, PANE, SETTINGS];
    wait("three windows and one closed", 20 * second, || {
        all.iter().all(|title| !window(title).is_null()) && window(CLOSED).is_null()
    });
    pause(1500);
    let root = window(ROOT);

    // An assistive tool reads each window's own content. Reading brings nothing to the front.
    let reader = Reader::new().expect("UI Automation");
    for (title, id) in [(ROOT, "main"), (PANE, "detached-2"), (SETTINGS, "detached-3")] {
        match reader.read(window(title)) {
            Ok(seen) => check(
                seen.button == format!("Button of {id}") && seen.field == "Name" && seen.text.trim_end() == "Ada",
                || format!("{title} read as {seen:?}"),
            ),
            Err(error) => check(false, || format!("{title} could not be read: {error}")),
        }
    }
    let acted = reader.act(root);
    check(acted.is_ok(), || format!("the tool could not act: {acted:?}"));
    pause(300);
    let got = requests.lock().unwrap().clone();
    for action in ["Click Node(NodeKey(1))", "Focus Node(NodeKey(2))"] {
        check(got.contains(&("main".into(), action.into())), || format!("no {action} in {got:?}"));
    }

    // Size, minimise, restore.
    for (width, height) in [(460, 300), (380, 260)] {
        resize(root, width, height);
        pause(200);
    }
    // SAFETY: windows of this process, and a rectangle that outlives the call.
    unsafe {
        ShowWindowAsync(root, SW_SHOWMINNOACTIVE);
        pause(400);
        check(IsIconic(root) != 0, || "not minimised".into());
        ShowWindowAsync(root, SW_SHOWNOACTIVATE);
        pause(400);
        check(IsIconic(root) == 0, || "not restored".into());
        // A monitor of 150 percent: what is 80 wide becomes 120 pixels wide.
        let before = reader.read(root).expect("read before").place;
        let mut area: RECT = std::mem::zeroed();
        GetWindowRect(root, &mut area);
        let mut answer = 0;
        SendMessageTimeoutW(root, WM_DPICHANGED, 144 << 16 | 144, &raw const area as isize, SMTO_NORMAL, 3000, &mut answer);
        pause(500);
        let after = reader.read(root).expect("read after").place;
        check((before[2] - before[0], after[2] - after[0]) == (80, 120), || {
            format!("the button does not follow the scale: {before:?} {after:?}")
        });
        // Typing.
        PostMessageW(root, WM_NCACTIVATE, 1, 0);
        PostMessageW(root, WM_SETFOCUS, 0, 0);
        for key in setting("HSK_TYPED").to_uppercase().bytes() {
            for (message, flags) in [(WM_KEYDOWN, 1), (WM_KEYUP, 0xC000_0001u32 as i32 as isize)] {
                PostMessageW(root, message, usize::from(key), flags | 0x1E_0000);
            }
        }
        PostMessageW(root, WM_KILLFOCUS, 0, 0);
        pause(1500);
    }

    // Idle: nothing is drawn, and the watcher does not take it for a freeze.
    let before = layer(c"hsk_submits");
    std::thread::sleep(IDLE);
    let drawn = layer(c"hsk_submits") - before;
    println!("idle for {IDLE:?}: {drawn} submissions");
    check(drawn == 0, || format!("{drawn} submissions while idle"));
    check(freeze_records() == 0, || "an idle program was recorded as frozen".into());

    // A window that blocks the program while it opens, with other threads busy: the watcher must record the freeze.
    keep_drawing(|| blocked.load(SeqCst));
    let frozen = Instant::now();
    let seen = wait("a freeze record", 20 * second, || freeze_records() > 0);
    println!("freeze recorded: {seen} after {:?}", frozen.elapsed());
    check(blocked.load(SeqCst), || "the record came after the freeze".into());
    release.store(true, SeqCst);
    pause(1000);
    // SAFETY: as above.
    unsafe {
        check(layer(c"hsk_device_waits") == 0, || "the whole device was waited for while drawing".into());
        check(!all.iter().any(|title| GetForegroundWindow() == window(title)), || "a quiet window is in front".into());
        PostMessageW(root, WM_CLOSE, 0, 0);
    }
}

fn configure(run: &str, config: &mut ProgramConfig) -> Option<std::thread::JoinHandle<()>> {
    config.title = ROOT.to_owned();
    config.size = LogicalSize::new(400.0, 260.0);
    config.placement = Some(Placement::At(PhysicalPosition::new(40, 40)));
    let two = vec![Action::AwaitPresented(1), open(WindowKind::DetachedPane, PANE)];
    match run {
        "full" => {
            let requests = Requests::default();
            let (blocked, release) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
            config.argus = Some(Argus::new(PlainUi::new()).with_content(Box::new(Screen(requests.clone()))));
            config.plan = vec![
                Action::AwaitPresented(1),
                open(WindowKind::DetachedPane, CLOSED),
                open(WindowKind::DetachedPane, PANE),
                open(WindowKind::DetachedSettings, SETTINGS),
                Action::AwaitCreated(4),
                Action::AwaitPresented(4),
                Action::CloseDetached(0),
                Action::AwaitSurvivors,
                Action::AwaitPresented(FRAMES_BEFORE_FREEZE),
                open(WindowKind::DetachedPane, FROZEN),
            ];
            let (blocks, released, mut opened) = (blocked.clone(), release.clone(), 0);
            config.content = Some(Box::new(move |_, _, _| {
                opened += 1;
                if opened == 5 {
                    blocks.store(true, SeqCst);
                    let root = window(ROOT) as isize;
                    for _ in 0..4 {
                        let released = released.clone();
                        std::thread::spawn(move || {
                            while !released.load(SeqCst) {
                                // SAFETY: a plain message to a window of this process.
                                unsafe { PostMessageW(root as HWND, WM_NULL, 0, 0) };
                                std::thread::sleep(Duration::from_millis(1));
                            }
                        });
                    }
                    let start = Instant::now();
                    while !released.load(SeqCst) && start.elapsed() < Duration::from_secs(25) {
                        pause(20);
                    }
                    blocks.store(false, SeqCst);
                }
                Ok(())
            }));
            return Some(std::thread::spawn(move || drive(&requests, &blocked, &release)));
        }
        "hold" | "panic" => {
            let crash = run == "panic";
            config.plan = two;
            config.content = Some(Box::new(move |_, _, kind| {
                if kind != WindowKind::Root {
                    if crash {
                        panic!("{}", setting("HSK_TYPED"));
                    }
                    println!("READY");
                }
                Ok(())
            }));
        }
        _ => {
            config.plan = two;
            config.end_after = EndAfter { time: Some(Duration::from_secs(30)), frames_presented: Some(120) };
            return Some(std::thread::spawn(|| {
                if wait("a window", Duration::from_secs(10), || !window(ROOT).is_null()) {
                    keep_drawing(|| window(ROOT).is_null());
                }
            }));
        }
    }
    None
}

/// AC214-2, 3, 8 and 11 as the program counted them.
fn full(outcome: &ProgramOutcome) {
    let Some(report) = &outcome.report else { return check(false, || "no report".into()) };
    let (run, present) = (&report.run, &report.present);
    let facts = [
        ("ended clean", outcome.kind == ExitKind::Clean),
        ("five windows, all gone", run.windows_created == 5 && run.windows_destroyed == 5 && run.windows_left == 0),
        ("never in front", run.quiet_broken == 0),
        ("one device for all", report.ledger_generations == 1 && report.ledger_admitted == 5 && report.claims_peak == 4),
        ("the others went on after one closed", report.survivors_presented == Some(true)),
        ("the plan was carried out", report.plan_done && report.plan_refused == 0 && report.key_reuse == 0),
        ("swapchains replaced and suspended", present.swapchains_replaced >= 3 && present.suspends >= 1),
        ("every surface released once", present.surfaces_released == 5 && present.targets_released == 5),
        ("claims settled", report.settled && present.claims_settled == 5 && present.claims_abandoned == 0),
        ("no errors", present.errors == 0 && present.device_losses == 0),
        ("typed input", report.inputs_typed > 0),
        ("trees attached", report.attach_refused == 0 && report.access_code.is_none()),
        ("the end is in the ring", report.ring_marked),
        ("the watcher agreed", report.watcher == Some(WatcherAck::Acknowledged)),
    ];
    for (fact, holds) in facts {
        check(holds, || format!("{fact}: {report:?}"));
    }
}

pub fn run(run: &str) -> i32 {
    std::panic::set_hook(Box::new(|panic| eprintln!("HOOK {panic}")));
    let handler = crash_handler();
    let authority = DeviceAuthority::Test(TestBinary::declare("handshake_shell_checks"));
    println!("{}", authority.receipt());
    let started = palmistry::start(Some(&PathBuf::from(setting("HSK_DIR")).join("run.ring")));
    println!("{}", started.state_line());
    let Started { ring, watcher, lease, .. } = started;
    check(watcher.confirmed(), || "the watcher did not prove who it is".into());
    let mut config = ProgramConfig::new(ring);
    let driver = configure(run, &mut config);
    let outcome = run_program(config, authority, Box::new(watcher));
    drop(lease);
    if let Some(driver) = driver {
        check(driver.join().is_ok(), || "the steps stopped early".into());
    }
    check(crash_handler() == handler, || "the crash handler was changed".into());
    if run == "full" {
        full(&outcome);
    }
    if let Some(state) = &outcome.unavailable {
        println!("{}\n{}", state.line(), state.text());
    }
    println!("{}\n{:?}", outcome.line(), outcome.report);
    i32::from(outcome.kind.code())
}
