//! The real shell program with Kumihimo's pages in its windows, its watcher and its Argus connection. Another process
//! (`client`) uses it: AC213-4 and AC213-6. Then it is left alone for a minute (AC213-9) and closed (AC213-10).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

use handshake_diag_ring::ring::DiagRingReaderV2;
use handshake_shell::palmistry::{self, Started};
use handshake_shell::{
    run_program, Action, Argus, ArgusContent, DetachedSpec, ExitKind, IssuedAuthority, ProgramConfig, WatcherAck,
    WindowKind,
};
use handshake_shell_accessibility::accesskit;
use handshake_shell_accessibility::{AccessRequest, AccessTarget, NodeKey, RequestData, SemanticFrame};
use handshake_shell_gate::kumihimo_frame::{install_window_painter, FrameSlot};
use handshake_shell_window::{LogicalSize, PhysicalPosition, Placement};
use kumihimo_ui::semantic::fnv64;
use mcp_wire::plain::PlainUi;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};

use crate::page::{self, Page, BUTTON, FIELD};
use crate::{check, fact, setting, wide};

pub const ROOT: &str = "gate shell root";
pub const PANE: &str = "gate shell pane";
const IDLE: Duration = Duration::from_secs(60);

static SLOTS: [FrameSlot; 2] = [FrameSlot::new(), FrameSlot::new()];
/// Frames built for both windows.
static FRAMES: AtomicU64 = AtomicU64::new(0);

type Pages = Rc<RefCell<BTreeMap<String, Page>>>;

/// The pages as Argus and assistive tools reach them.
struct Content(Pages);

impl ArgusContent for Content {
    fn frame(&mut self, id: &str) -> SemanticFrame {
        self.0.borrow_mut().get_mut(id).map(Page::semantics).unwrap_or_default()
    }

    fn apply(&mut self, id: &str, request: &AccessRequest) -> bool {
        let mut pages = self.0.borrow_mut();
        let Some(page) = pages.get_mut(id) else { return false };
        let AccessTarget::Node(NodeKey(target)) = request.target() else { return false };
        match (request.action(), request.data()) {
            (accesskit::Action::Click, _) if target == fnv64(BUTTON) => page.clicks += 1,
            (accesskit::Action::Focus, _) => page.focused = target == fnv64(FIELD),
            (accesskit::Action::SetValue, Some(RequestData::Value(text))) if target == fnv64(FIELD) => {
                let _ = page.edit.set_text(text);
            }
            _ => return false,
        }
        true
    }
}

pub fn find(title: &str) -> HWND {
    // SAFETY: the title outlives the call.
    unsafe { FindWindowW(std::ptr::null(), wide(title).as_ptr()) }
}

pub fn wait(limit: Duration, done: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn freezes() -> usize {
    let records = std::fs::read_dir(setting("HANDSHAKE_PALMISTRY_SURVIVOR_DIR")).expect("the records' folder");
    let frozen = |path| std::fs::read_to_string(path).is_ok_and(|text| text.contains("\"Freeze\""));
    records.flatten().filter(|entry| frozen(entry.path())).count()
}

/// A minute without input: nothing is drawn, the heartbeat goes on, the watcher finds nothing wrong.
fn idle(ring: &PathBuf, nonce: [u8; 16]) {
    let reader = match DiagRingReaderV2::open(ring, nonce) {
        Ok(reader) => reader,
        Err(error) => return check(9, false, "the ring is read", error),
    };
    let (start, before) = (Instant::now(), FRAMES.load(SeqCst));
    let (mut last, mut beats, mut longest) = (None, 0u64, Duration::ZERO);
    while start.elapsed() < IDLE {
        if let Some(beat) = reader.read_heartbeat() {
            if let Some((counter, at)) = last {
                if beat.counter != counter {
                    beats += beat.counter.wrapping_sub(counter);
                    longest = longest.max(Duration::from_nanos(beat.timestamp_nanos.saturating_sub(at)));
                }
            }
            last = Some((beat.counter, beat.timestamp_nanos));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let drawn = FRAMES.load(SeqCst) - before;
    check(9, drawn == 0, "60 s without input draw nothing", format!("{drawn} frames"));
    let good = beats >= 240 && longest <= Duration::from_millis(250);
    check(9, good, "the heartbeat comes at least every 250 ms", format!("{beats} beats, longest gap {longest:?}"));
    check(9, freezes() == 0, "the watcher records no freeze", freezes());
}

fn drive(ui: &PlainUi, ring: &PathBuf, nonce: [u8; 16]) {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("a runtime");
    let server = runtime.block_on(Argus::serve(ui)).expect("the steering server");
    let there = wait(Duration::from_secs(20), || !find(PANE).is_null() && FRAMES.load(SeqCst) >= 2);
    check(6, there, "both windows are there", FRAMES.load(SeqCst));
    std::thread::sleep(Duration::from_millis(500));
    let client = std::process::Command::new(std::env::current_exe().expect("this program"))
        .arg("client")
        .env("HSK_ADDRESS", server.tcp_addr())
        .env("HSK_TOKEN", &server.binding().token)
        .env_remove("VK_INSTANCE_LAYERS")
        .status();
    let good = client.as_ref().is_ok_and(std::process::ExitStatus::success);
    check(4, good, "the other process did all its steps", format!("{client:?}"));
    std::thread::sleep(Duration::from_secs(1));
    idle(ring, nonce);
    // SAFETY: a plain message to a window of this process.
    unsafe { PostMessageW(find(ROOT), WM_CLOSE, 0, 0) };
    drop(server);
}

pub fn run() {
    let folder = PathBuf::from(setting("HSK_DIR"));
    // The server notes its address under this folder.
    std::env::set_var("LOCALAPPDATA", &folder);
    let ring_file = folder.join("run.ring");
    let Started { ring, watcher, lease, inputs, .. } = palmistry::start(Some(&ring_file));
    check(9, watcher.confirmed(), "the watcher proved who it is", "");

    let fonts = page::fonts();
    let pages: Pages = Rc::default();
    for id in ["main", "detached-1"] {
        pages.borrow_mut().insert(id.to_owned(), Page::new(&fonts, &format!("This is {id}"), "Ada"));
    }
    let ui = PlainUi::new();
    let mut config = ProgramConfig::new(ring);
    config.title = ROOT.to_owned();
    config.size = LogicalSize::new(640.0, 360.0);
    config.placement = Some(Placement::At(PhysicalPosition::new(40, 40)));
    config.argus = Some(Argus::new(ui.clone()).with_content(Box::new(Content(pages.clone()))));
    let pane = DetachedSpec::new(WindowKind::DetachedPane, PANE, LogicalSize::new(480.0, 300.0)).expect("a pane");
    config.plan = vec![Action::AwaitPresented(1), Action::Open(pane)];
    config.content = Some(Box::new(move |shell, window, kind| {
        let (id, slot) = if kind == WindowKind::Root { ("main", &SLOTS[0]) } else { ("detached-1", &SLOTS[1]) };
        let scale = shell.control().window_state(window).map_or(1.0, |state| state.scale.factor() as f32);
        let pages = pages.clone();
        install_window_painter(shell, window, slot, move |_, extent| {
            FRAMES.fetch_add(1, SeqCst);
            let mut pages = pages.borrow_mut();
            let page = pages.get_mut(id).expect("its page");
            Ok((page.draw((extent.width, extent.height), scale), page::ground()))
        })
    }));
    let nonce = inputs.launch_nonce;
    let driver = std::thread::spawn(move || drive(&ui, &ring_file, nonce));
    let outcome = run_program(config, IssuedAuthority::for_checks(), Box::new(watcher));
    drop(lease);
    check(9, driver.join().is_ok(), "the steps were carried out", "");
    let Some(report) = &outcome.report else { return check(9, false, "the program ran", outcome.line()) };
    let healthy = outcome.kind == ExitKind::Clean && report.watcher == Some(WatcherAck::Acknowledged);
    check(9, healthy, "ended clean, and the watcher agreed", outcome.line());
    check(4, report.run.quiet_broken == 0, "no window was ever active", report.run.quiet_broken);
    let one = report.ledger_generations == 1 && report.ledger_admitted == 2 && report.present.errors == 0;
    check(6, one, "one device drew both windows", format!("{:?}", report.present));
    check(10, report.settled, "the program's memory is all given back", report.settled);
    fact("shell run", format!("{report:?}"));
}
