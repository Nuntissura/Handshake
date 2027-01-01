//! A model at the steering connection of the running program, with the program's own adapter (`argus.rs`) between them.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use frame_capture::CaptureFailure;
use handshake_shell::{Argus, ArgusContent, ProgramConfig};
use handshake_shell_accessibility::accesskit::{Action, Node, Rect, Role};
use handshake_shell_accessibility::{AccessRequest, NodeKey, RequestData, SemanticFrame, SemanticNode};
use mcp_wire::plain::PlainUi;
use semantic_snapshot::FrameState;
use serde_json::{json, Value};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE, WM_KEYDOWN, WM_NCACTIVATE, WM_SETFOCUS};

use crate::check;
use crate::program::{pause, setting, wait, window, ROOT};

const BUTTON: &str = "check.button";
const PASSWORD: &str = "account.password";
const SHOWN: &str = "the-password-on-screen";
const TYPED: &str = "a-password-typed-by-a-model";

/// What the check and the program's content share.
#[derive(Default)]
struct Shared {
    clicks: AtomicU32,
    typed: Mutex<String>,
    /// Hold the program at its next frame, before it takes what a model asked; and that it is held.
    hold: AtomicBool,
    held: AtomicBool,
}

/// A button and a password field that carelessly carries its own text.
struct Form(Arc<Shared>);

impl ArgusContent for Form {
    fn frame(&mut self, _: &str) -> SemanticFrame {
        let mut button = Node::new(Role::Button);
        button.set_author_id(BUTTON);
        button.set_bounds(Rect::new(10.0, 10.0, 90.0, 40.0));
        button.add_action(Action::Click);
        let mut password = Node::new(Role::PasswordInput);
        password.set_author_id(PASSWORD);
        password.set_bounds(Rect::new(10.0, 50.0, 190.0, 80.0));
        password.set_value(SHOWN);
        password.add_action(Action::SetValue);
        SemanticFrame {
            name: Some("form".to_owned()),
            top: vec![NodeKey(1), NodeKey(2)],
            nodes: vec![SemanticNode::new(NodeKey(1), button), SemanticNode::new(NodeKey(2), password)],
            focus: None,
        }
    }

    fn apply(&mut self, _: &str, request: &AccessRequest) -> bool {
        match (request.action(), request.data()) {
            (Action::Click, _) => {
                self.0.clicks.fetch_add(1, SeqCst);
            }
            (Action::SetValue, Some(RequestData::Value(value))) => self.0.typed.lock().unwrap().clone_from(value),
            _ => return false,
        }
        true
    }

    fn operator_input(&self, _: &str) -> bool {
        let start = Instant::now();
        while self.0.hold.load(SeqCst) && start.elapsed() < Duration::from_secs(4) {
            self.0.held.store(true, SeqCst);
            pause(2);
        }
        self.0.held.store(false, SeqCst);
        false
    }

    fn secret_matches(&self, _: &str, _: &str, value: &str) -> bool {
        *self.0.typed.lock().unwrap() == value
    }
}

struct Model {
    address: String,
    token: String,
}

impl Model {
    fn ask(&self, method: &str, params: Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": method, "params": params, "session_token": self.token,
            "client_session_id": "check", "agent_label": "check",
        });
        let mut stream = TcpStream::connect(&self.address).expect("the steering connection");
        stream.set_read_timeout(Some(Duration::from_secs(20))).expect("a time limit");
        stream.write_all(format!("{request}\n").as_bytes()).expect("a request");
        let mut answer = String::new();
        BufReader::new(stream).read_line(&mut answer).expect("an answer");
        serde_json::from_str(&answer).expect("one line of JSON")
    }

    /// `method` on the screen as it is now; asked again when the screen moved on in between.
    fn on_screen(&self, method: &str, mut params: Value) -> Value {
        for _ in 0..20 {
            let windows = self.ask("argus.list_windows", json!({}));
            params["window_id"] = json!("main");
            params["expected_revision"] = windows["result"]["windows"][0]["revision"].clone();
            let answer = self.ask(method, params.clone());
            if !answer.to_string().contains("stale") {
                return answer;
            }
        }
        panic!("the screen never held still");
    }
}

/// A key arrives in the window, and the program is held in the frame it causes, until `hold` is taken back.
fn hold_after_a_key(shared: &Shared) {
    shared.hold.store(true, SeqCst);
    // SAFETY: a plain message to a window of this process.
    unsafe { PostMessageW(window(ROOT), WM_KEYDOWN, 0x74, 0x003F_0001) };
    wait("the program at its frame", Duration::from_secs(5), || shared.held.load(SeqCst));
}

pub fn configure(config: &mut ProgramConfig) -> std::thread::JoinHandle<()> {
    // The server notes its address under this folder.
    std::env::set_var("LOCALAPPDATA", setting("HSK_DIR"));
    let (ui, shared) = (PlainUi::new(), Arc::new(Shared::default()));
    config.argus = Some(Argus::new(ui.clone()).with_content(Box::new(Form(shared.clone()))));
    std::thread::spawn(move || {
        drive(&ui, &shared);
        // SAFETY: as above.
        unsafe { PostMessageW(window(ROOT), WM_CLOSE, 0, 0) };
    })
}

fn drive(ui: &PlainUi, shared: &Shared) {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("a runtime");
    let mut server = runtime.block_on(Argus::serve(ui)).expect("the steering server");
    let model = Model { address: server.tcp_addr().to_owned(), token: server.binding().token.clone() };
    let clicks = || shared.clicks.load(SeqCst);
    let expect = |good: bool, what: &str, seen: &dyn std::fmt::Debug| check(good, || format!("{what}: {seen:?}"));
    wait("a screen", Duration::from_secs(20), || matches!(ui.frame_state("main"), Some(FrameState::Presented { .. })));
    // SAFETY: plain messages to a window of this process.
    unsafe {
        PostMessageW(window(ROOT), WM_NCACTIVATE, 1, 0);
        PostMessageW(window(ROOT), WM_SETFOCUS, 0, 0);
    }
    pause(300);

    let stranger = Model { address: model.address.clone(), token: "0".repeat(64) };
    for method in ["argus.inspect", "argus.click", "argus.screenshot"] {
        let answer = stranger.ask(method, json!({"target": BUTTON}));
        expect(answer.get("result").is_none() && answer["error"]["code"] == -32001, "a wrong token", &answer);
    }
    let old = model.ask("argus.click", json!({"window_id": "main", "expected_revision": u64::MAX, "target": BUTTON}));
    expect(old.get("result").is_none(), "a click on another screen than the one shown", &old);
    expect(clicks() == 0, "refused clicks were carried out", &clicks());
    let good = model.on_screen("argus.click", json!({"target": BUTTON}));
    expect(good.get("error").is_none() && clicks() == 1, "a proper click", &good);

    // A key came before the click was taken: the person is at work.
    hold_after_a_key(shared);
    std::thread::scope(|scope| {
        let busy = scope.spawn(|| model.on_screen("argus.click", json!({"target": BUTTON})));
        pause(1000);
        shared.hold.store(false, SeqCst);
        let busy = busy.join().expect("an answer");
        expect(clicks() == 1, "a click while the person works", &busy);
    });

    let set = model.on_screen("argus.set_value", json!({"target": PASSWORD, "value": TYPED}));
    expect(*shared.typed.lock().unwrap() == TYPED, "the password did not reach its field", &set);
    let seen = [set, model.ask("argus.inspect", json!({})), model.on_screen("argus.inspect", json!({}))];
    for answer in &seen {
        let text = answer.to_string();
        expect(!text.contains(SHOWN) && !text.contains(TYPED), "a model sees a password", answer);
    }
    expect(seen[2].to_string().contains(BUTTON), "the screen itself is readable", &seen[2]);

    // Sign-out while a screenshot is under way.
    hold_after_a_key(shared);
    let slot = ui.captures();
    let shot = std::thread::spawn(move || slot.try_capture("main"));
    pause(300);
    ui.retire();
    shared.hold.store(false, SeqCst);
    let shot = shot.join().expect("the screenshot").map(|_| "a picture");
    expect(matches!(shot, Err(CaptureFailure::Revoked)), "a screenshot after sign-out", &shot);
    pause(300);
    for method in ["argus.inspect", "argus.list_windows", "argus.screenshot", "argus.click"] {
        let answer = model.ask(method, json!({"target": BUTTON, "window_id": "main", "expected_revision": 1}));
        expect(answer.get("result").is_none() && answer["error"]["code"] == -32001, "after sign-out", &answer);
    }
    let state = ui.frame_state("main");
    expect(!matches!(state, Some(FrameState::Presented { .. })), "the old screen is back", &state);
    server.shutdown();
}
