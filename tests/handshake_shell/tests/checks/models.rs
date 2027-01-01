//! What a model can see and do over the steering connection.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use frame_capture::{CaptureFailure, PixelFormat, RawFrame};
use handshake_shell_accessibility::accesskit::{Action, ActionData, Node, NodeId, Role, Tree, TreeUpdate};
use mcp_wire::plain::PlainUi;
use semantic_snapshot::{FrameState, WindowGeometry};
use serde_json::{json, Value};

use crate::host::root;

const BUTTON: &str = "check.button";
const PASSWORD: &str = "account.password";
const SHOWN: &str = "the-password-on-screen";
const TYPED: &str = "a-password-typed-by-a-model";
const SIZE: WindowGeometry = WindowGeometry { physical_width: 400, physical_height: 300, scale: 1.0 };

/// A screen with a button and a password field that carelessly carries its own text.
fn tree() -> TreeUpdate {
    let mut window = Node::new(Role::Window);
    window.set_children(vec![NodeId(2), NodeId(3)]);
    let mut button = Node::new(Role::Button);
    button.set_author_id(BUTTON);
    button.add_action(Action::Click);
    let mut password = Node::new(Role::PasswordInput);
    password.set_author_id(PASSWORD);
    password.set_value(SHOWN);
    password.add_action(Action::SetValue);
    TreeUpdate {
        nodes: vec![(NodeId(1), window), (NodeId(2), button), (NodeId(3), password)],
        tree: Some(Tree::new(NodeId(1))),
        focus: NodeId(1),
    }
}

fn picture() -> RawFrame {
    RawFrame {
        width: 2,
        height: 2,
        format: PixelFormat::Rgba8,
        texels: vec![255; 16],
        renderer: "check".to_owned(),
        revision: 1,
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

/// PROT-053, 076, 077, 078, 079.
#[test]
fn a_model_needs_the_token_sees_no_password_and_loses_all_at_sign_out() {
    // The server notes its address under this folder.
    std::env::set_var("LOCALAPPDATA", root());
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("a runtime");
    let ui = PlainUi::new();
    let mut server = runtime.block_on(ui.serve_presented()).expect("the steering server");
    let model = Model { address: server.tcp_addr().to_owned(), token: server.binding().token.clone() };
    let (clicks, typed) = (Arc::new(AtomicU32::new(0)), Arc::new(Mutex::new(String::new())));
    let (person, stop) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    // The program: it shows the screen and carries out what the model asks.
    let program = {
        let (ui, clicks, typed, person, stop) = (ui.clone(), clicks.clone(), typed.clone(), person.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(SeqCst) {
                if person.load(SeqCst) {
                    ui.operator_input("main");
                }
                for request in ui.begin_frame("main") {
                    match (request.action, request.data) {
                        (Action::Click, _) => {
                            clicks.fetch_add(1, SeqCst);
                            ui.applied("main", BUTTON);
                        }
                        (Action::SetValue, Some(ActionData::Value(value))) => {
                            *typed.lock().unwrap() = value.to_string();
                            ui.applied_secret("main", PASSWORD, 3, &value);
                        }
                        _ => {}
                    }
                }
                ui.presented("main", &tree(), SIZE).expect("a screen");
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    let mut wrong = Vec::new();
    let mut check = |good: bool, what: &str, seen: &dyn std::fmt::Debug| {
        if !good {
            wrong.push(format!("{what}: {seen:?}"));
        }
    };
    while ui.frame_state("main") == Some(FrameState::NoFrameYet) {
        std::thread::sleep(Duration::from_millis(5));
    }

    let stranger = Model { address: model.address.clone(), token: "0".repeat(64) };
    for method in ["argus.inspect", "argus.click", "argus.screenshot"] {
        let answer = stranger.ask(method, json!({"target": BUTTON}));
        check(answer.get("result").is_none() && answer["error"]["code"] == -32001, "a wrong token", &answer);
    }
    let old = model.ask("argus.click", json!({"window_id": "main", "expected_revision": u64::MAX, "target": BUTTON}));
    check(old.get("result").is_none(), "a click on another screen than the one shown", &old);
    check(clicks.load(SeqCst) == 0, "refused clicks were carried out", &clicks);
    let good = model.on_screen("argus.click", json!({"target": BUTTON}));
    check(good.get("error").is_none() && clicks.load(SeqCst) == 1, "a proper click", &good);
    person.store(true, SeqCst);
    std::thread::sleep(Duration::from_millis(50));
    let busy = model.on_screen("argus.click", json!({"target": BUTTON}));
    check(clicks.load(SeqCst) == 1, "a click while the person works", &busy);
    person.store(false, SeqCst);
    std::thread::sleep(Duration::from_millis(50));

    let set = model.on_screen("argus.set_value", json!({"target": PASSWORD, "value": TYPED}));
    check(*typed.lock().unwrap() == TYPED, "the password did not reach its field", &set);
    let seen = [set, model.ask("argus.inspect", json!({})), model.on_screen("argus.inspect", json!({}))];
    for answer in &seen {
        let text = answer.to_string();
        check(!text.contains(SHOWN) && !text.contains(TYPED), "a model sees a password", answer);
    }
    check(seen[2].to_string().contains(BUTTON), "the screen itself is readable", &seen[2]);

    // Sign-out while a screenshot is under way.
    let slot = ui.captures();
    let shot = std::thread::spawn(move || slot.try_capture("main"));
    let order = (0..500)
        .find_map(|_| {
            std::thread::sleep(Duration::from_millis(5));
            ui.captures().take_order()
        })
        .expect("the screenshot was asked for");
    ui.retire();
    order.settle(Ok(picture()));
    let shot = shot.join().expect("the screenshot").map(|_| "a picture");
    check(matches!(shot, Err(CaptureFailure::Revoked)), "a screenshot after sign-out", &shot);
    std::thread::sleep(Duration::from_millis(50));
    for method in ["argus.inspect", "argus.list_windows", "argus.screenshot", "argus.click"] {
        let answer = model.ask(method, json!({"target": BUTTON, "window_id": "main", "expected_revision": 1}));
        check(answer.get("result").is_none() && answer["error"]["code"] == -32001, "after sign-out", &answer);
    }
    check(!matches!(ui.frame_state("main"), Some(FrameState::Presented { .. })), "the old screen is back", &ui.frame_state("main"));
    stop.store(true, SeqCst);
    program.join().expect("the program");
    server.shutdown();
    assert!(wrong.is_empty(), "{wrong:#?}");
}
