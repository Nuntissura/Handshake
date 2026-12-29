//! The shared conformance suite (MT-215 AC215-2): one list of requests and expected responses, run over TCP against a
//! server each host runs on its own UI. A failure panics with the case it belongs to.
//!
//! The host's fixture shows these widgets in its main window and keeps presenting frames while the suite runs:
//! - [`BUTTON`], a button. Each click it carries out raises the count and is acknowledged.
//! - [`STATUS`], a label reading `clicks: <count>`.
//! - [`FIELD`], a one-line text field holding [`FIELD_INITIAL`] that takes a value from a set-value action.
//! - [`DISABLED`], a disabled button.
//!
//! Controlled fixtures use a small PNG. A live shell reports its physical capture size.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

pub const BUTTON: &str = "conformance.button";
pub const STATUS: &str = "conformance.status";
pub const FIELD: &str = "conformance.field";
pub const DISABLED: &str = "conformance.disabled";
pub const FIELD_INITIAL: &str = "initial";
pub const CAPTURE_WIDTH: u32 = 4;
pub const CAPTURE_HEIGHT: u32 = 3;

const TYPED: &str = "typed by argus";

/// Keep discovery under the test target until the runtime and server are both down.
pub fn with_binding(run: fn()) {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("mcp-wire-conformance-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&dir).expect("create isolated discovery directory");
    let key = if cfg!(windows) { "LOCALAPPDATA" } else { "XDG_DATA_HOME" };
    let previous = std::env::var_os(key);
    std::env::set_var(key, &dir);
    let result = std::panic::catch_unwind(run);
    match previous {
        Some(value) => std::env::set_var(key, value),
        None => std::env::remove_var(key),
    }
    let cleanup = std::fs::remove_dir_all(dir);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
    cleanup.expect("remove isolated discovery directory");
}

pub struct Pump {
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Pump {
    pub fn spawn(run: impl FnOnce(Arc<AtomicBool>) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let worker = std::thread::spawn(move || run(flag));
        Self { stop, worker: Some(worker) }
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if let Err(panic) = worker.join() {
                if !std::thread::panicking() {
                    std::panic::resume_unwind(panic);
                }
            }
        }
    }
}

pub struct Widgets {
    pub clicks: u32,
    pub field: String,
}

impl Widgets {
    pub fn new() -> Self {
        Self { clicks: 0, field: FIELD_INITIAL.to_owned() }
    }
}

pub trait Fixture {
    /// The TCP address of the running server.
    fn address(&self) -> String;
    /// Its session token.
    fn token(&self) -> String;
    /// While `true`, every frame carries Operator input. Returns once the next frame is bound to see it.
    fn set_operator_active(&self, active: bool);
    /// Whether the host owns its windows and states their physical size and scale in `argus.inspect`.
    fn reports_window_geometry(&self) -> bool {
        false
    }
    fn check_capture(
        &self, _window_id: &str, _sha256: &str, _request_id: u64,
    ) -> Option<frame_capture::CaptureAttribution> {
        None
    }
    fn capture_size(&self, _window_id: &str) -> (u32, u32) {
        (CAPTURE_WIDTH, CAPTURE_HEIGHT)
    }
    /// A second window showing the same widgets with its own state, for a host that has one.
    fn detached_window(&self) -> Option<String> {
        None
    }
}

struct Client {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    token: String,
    next_id: u64,
    geometry: bool,
    session: &'static str,
    agent: &'static str,
    cases: BTreeSet<String>,
}

impl Client {
    async fn connect(fixture: &dyn Fixture, session: &'static str, agent: &'static str) -> Self {
        let stream = TcpStream::connect(fixture.address()).await.expect("connect to the fixture server");
        let (reader, writer) = stream.into_split();
        let geometry = fixture.reports_window_geometry();
        Self { reader: BufReader::new(reader), writer, token: fixture.token(), next_id: 0, geometry, session, agent, cases: BTreeSet::new() }
    }

    async fn send(&mut self, method: &str, params: Value, token: &str) -> Value {
        self.next_id += 1;
        let mut line = json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": method,
            "params": params,
            "session_token": token,
            "client_session_id": self.session,
            "agent_label": self.agent,
        })
        .to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.expect("write a request");
        let mut response = String::new();
        let read = tokio::time::timeout(Duration::from_secs(20), self.reader.read_line(&mut response))
            .await
            .unwrap_or_else(|_| panic!("{method}: no response in time"))
            .expect("read a response");
        assert!(read > 0, "{method}: the server closed the connection");
        let response: Value = serde_json::from_str(&response).expect("a response is one JSON line");
        assert_eq!(response["jsonrpc"], "2.0", "{method}");
        assert_eq!(response["id"], self.next_id, "{method}");
        self.record(method, &params, &response);
        response
    }

    fn record(&mut self, method: &str, params: &Value, response: &Value) {
        // Compare wire fields and stable outcomes without credentials, UI content or pixel data.
        let mut case = json!({
            "jsonrpc": response["jsonrpc"], "method": method, "params": params,
            "client_session_id": self.session, "agent_label": self.agent,
        });
        if let Some(revision) = params.get("expected_revision") {
            if revision != u64::MAX {
                assert!(revision.is_u64());
                case["params"]["expected_revision"] = json!("listed revision");
            }
        }
        if let Some(error) = response.get("error") {
            assert_keys(response, &["jsonrpc", "id", "error"], "error response");
            assert_keys(error, &["code", "message"], "error");
            assert!(error["message"].is_string());
            case["error"] = error.clone();
            if error["code"] == -32602 && params["expected_revision"] != u64::MAX
                && error["message"].as_str().is_some_and(|s| s.contains("stale"))
            {
                return;
            }
        } else {
            assert_keys(response, &["jsonrpc", "id", "result"], "success response");
            let result = &response["result"];
            let mut fields = wire_types(result);
            if self.geometry && method == "argus.inspect" {
                fields.remove("window_geometry");
            }
            case["result"] = Value::Object(fields);
            for name in [
                "status", "target", "expected_action", "expected_role", "agent_label",
                "window_id", "window_epoch", "captured_revision", "rejection", "durability_error",
            ] {
                if let Some(value) = result.get(name) {
                    case[name] = value.clone();
                }
            }
            if let Some(receipt) = result.get("receipt_id") {
                assert_keys(result, &RECEIPT_KEYS, method);
                assert_eq!(result["agent_label"], self.agent);
                assert!(result["agent_id"] == self.actor(), "receipt assigned to a different participant");
                assert_eq!(result["target"], params["target"]);
                assert_eq!(result["before_revision"], params["expected_revision"]);
                assert_eq!(result["after_revision"], result["revision"]);
                if let Some(value) = params.get("value") {
                    assert!(result["observed_value"] == *value, "value was not observed on the target");
                    case["observed_value"] = value.clone();
                }
                eprintln!("HSK_GPU HP215_RECEIPT {}", json!({
                    "id": receipt, "action_id": result["action_id"], "method": method, "client": self.session,
                    "before": result["before_revision"], "after": result["after_revision"],
                    "status": result["status"], "window": result["window_id"],
                }));
            }
            if let Some(windows) = result["windows"].as_array() {
                let root = windows.iter().find(|window| window["window_id"] == "main").unwrap();
                if root["snapshot_available"] != true {
                    return;
                }
                case["window"] = Value::Object(wire_types(root));
                for name in ["window_id", "epoch", "title", "closing", "snapshot_available"] {
                    case["window"][name] = root[name].clone();
                }
            }
            if let Some(snapshot) = result.get("snapshot").or_else(|| result.get("root").map(|_| result)) {
                case["snapshot"] = Value::Object(wire_types(snapshot));
                case["viewport"] = Value::Object(wire_types(&snapshot["viewport"]));
                case["viewport"]["source"] = snapshot["viewport"]["source"].clone();
                case["node"] = json!(keys(&snapshot["root"]));
                let button = node(&snapshot["root"], BUTTON).expect("button");
                let field = node(&snapshot["root"], FIELD).expect("field");
                let disabled = node(&snapshot["root"], DISABLED).expect("disabled button");
                let count = (0..=2).find(|n| shows(snapshot, STATUS, &format!("clicks: {n}"))).expect("counter");
                assert!(field["value"] == FIELD_INITIAL || field["value"] == TYPED, "unexpected fixture value");
                case["widgets"] = json!({
                    "button": button["role"], "field": field["role"], "value": field["value"],
                    "disabled": disabled["disabled"], "clicks": count,
                });
            }
        }
        if params["window_id"].as_str().is_none_or(|id| id == "main") {
            self.cases.insert(case.to_string());
        }
    }

    fn actor(&self) -> String {
        let id = mcp_wire::attribution::agent_id_for_token(&self.token);
        format!("{id}:client:{}", self.session)
    }

    fn verify_capture(
        &self, fixture: &dyn Fixture, id: &str, shot: &Value, readback: Option<&std::path::Path>,
    ) {
        assert_eq!(shot["window_id"], id);
        let digest = shot["sha256"].as_str().expect("capture digest");
        assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
        let png = shot["png_base64"].as_str().expect("PNG");
        assert!(png.starts_with("iVBORw0KGgo"));
        let actor = fixture.check_capture(id, digest, self.next_id);
        if self.geometry {
            let actor = actor.expect("the presented frame must be attributable");
            assert_eq!(actor.agent_label, self.agent);
            assert!(actor.session == self.actor(), "capture assigned to a different participant");
            assert_eq!(shot["window_epoch"], actor.window_epoch);
            assert_eq!(shot["admitted_revision"], actor.admitted_revision);
            assert_eq!(actor.correlation.len(), 64);
            assert!(actor.correlation.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        if let Some(directory) = readback {
            use std::io::Write;
            let file = directory.join(format!("{}-{digest}.b64", self.next_id));
            std::fs::File::create_new(file).expect("new public shell readback")
                .write_all(png.as_bytes()).expect("retain shell readback");
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let token = self.token.clone();
        self.send(method, params, &token).await
    }

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params).await;
        assert!(response.get("error").is_none(), "{method}");
        response["result"].clone()
    }

    async fn window(&mut self, window_id: &str) -> Value {
        let listed = self.result("argus.list_windows", json!({})).await;
        listed["windows"]
            .as_array()
            .expect("windows is an array")
            .iter()
            .find(|window| window["window_id"] == window_id)
            .unwrap_or_else(|| panic!("window {window_id} is not listed"))
            .clone()
    }

    async fn wait_for_window(&mut self, window_id: &str) -> Value {
        for _ in 0..500 {
            let window = self.window(window_id).await;
            if window["snapshot_available"] == true {
                return window;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("window {window_id} never presented a frame");
    }

    /// One request addressed to a window at its current revision, sent again if a frame replaced it in between.
    async fn on_window(&mut self, method: &str, window_id: &str, params: Value) -> (u64, Value) {
        for _ in 0..5 {
            let revision = self.window(window_id).await["revision"].as_u64().expect("revision is a number");
            let mut params = params.clone();
            params["window_id"] = json!(window_id);
            params["expected_revision"] = json!(revision);
            let response = self.call(method, params).await;
            let stale = response["error"]["message"].as_str().is_some_and(|message| message.contains("stale"));
            if !stale {
                return (revision, response);
            }
        }
        panic!("{method}: the window revision never held still");
    }
}

fn wire_types(value: &Value) -> serde_json::Map<String, Value> {
    value.as_object().expect("a JSON object").iter().map(|(key, value)| {
        let kind = match value {
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        (key.clone(), json!(kind))
    }).collect()
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("not an object"))
        .keys()
        .map(String::as_str)
        .collect()
}

fn assert_keys(value: &Value, expected: &[&str], case: &str) {
    assert_eq!(keys(value), expected.iter().copied().collect(), "{case}");
}

fn node<'a>(tree: &'a Value, author_id: &str) -> Option<&'a Value> {
    if tree["author_id"] == author_id {
        return Some(tree);
    }
    tree["children"].as_array()?.iter().find_map(|child| node(child, author_id))
}

/// A label's text is its value or its label, depending on the toolkit.
fn shows(snapshot: &Value, author_id: &str, text: &str) -> bool {
    node(&snapshot["root"], author_id)
        .is_some_and(|node| node["label"] == text || node["value"] == text)
}

const SNAPSHOT_KEYS: [&str; 4] = ["root", "captured_at_utc", "widget_count", "viewport"];
const SCOPED_KEYS: [&str; 3] = ["window_id", "window_epoch", "revision"];
const RECEIPT_KEYS: [&str; 18] = [
    "receipt_id", "action_id", "target", "expected_node_id", "expected_role", "expected_action",
    "expected_generation", "status", "observed_value", "rejection", "before_revision", "after_revision",
    "agent_id", "agent_label", "durability_error", "window_id", "window_epoch", "revision",
];

/// A screenshot names the window it shows, the process that drew it and the digest of the image.
fn assert_identifies(shot: &Value, window: &Value, case: &str) {
    assert_eq!(shot["viewport_id"], window["viewport_id"], "{case}");
    assert_eq!(shot["title"], window["title"], "{case}");
    assert!(shot["pid"].as_u64().is_some_and(|pid| pid > 0), "{case}");
    let digest = shot["sha256"].as_str().unwrap_or_default();
    eprintln!("HSK_GPU HP215_CAPTURE {}", json!({
        "method": case, "window": shot["window_id"], "sha256": digest,
        "width": shot["width"], "height": shot["height"],
    }));
}

async fn inspect(client: &mut Client, window_id: &str) -> Value {
    let (revision, response) = client.on_window("argus.inspect", window_id, json!({})).await;
    let mut result = response["result"].clone();
    if client.geometry {
        // The one field a host that owns its windows adds (AC215-3); everything else is the same for every host.
        let geometry = result
            .as_object_mut()
            .and_then(|result| result.remove("window_geometry"))
            .unwrap_or_else(|| panic!("no window geometry"));
        assert_keys(&geometry, &["physical_width", "physical_height", "scale"], "window geometry");
        let scale = geometry["scale"].as_f64().unwrap();
        assert!(scale > 0.0);
        for (physical, logical) in [("physical_width", "w"), ("physical_height", "h")] {
            let extent = geometry[physical].as_f64().unwrap() / scale;
            assert_eq!(result["snapshot"]["viewport"][logical].as_f64().unwrap() as f32, extent as f32);
        }
    }
    let mut expected = SCOPED_KEYS.to_vec();
    expected.extend(["snapshot", "internal_diagnostics"]);
    assert_keys(&result, &expected, "inspect of a window");
    assert_eq!(result["window_id"], window_id);
    assert_eq!(result["revision"], revision);
    result["snapshot"].clone()
}

async fn click(client: &mut Client, method: &str, window_id: &str, status: &str) {
    let (revision, response) = client.on_window(method, window_id, json!({ "target": BUTTON })).await;
    let receipt = &response["result"];
    assert_keys(receipt, &RECEIPT_KEYS, method);
    assert_eq!(receipt["status"], status, "{method}");
    assert_eq!(receipt["target"], BUTTON);
    assert_eq!(receipt["expected_action"], "Click");
    assert_eq!(receipt["before_revision"], revision);
    assert!(receipt["after_revision"].as_u64() >= Some(revision), "{method}");
}

// Only the shell fixture presents public controls on the physical renderer.
fn readback_directory() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    if env!("CARGO_PKG_NAME") != "handshake_shell" {
        return None;
    }
    let dir = PathBuf::from(std::env::var_os("HANDSHAKE_MT215_READBACK_DIR")?);
    let root = PathBuf::from(std::env::var_os("HANDSHAKE_ARTIFACTS_ROOT").expect("artifact root"));
    assert!(root.is_absolute() && dir.is_absolute());
    let dir = dir.canonicalize().expect("validator readback directory");
    let scope = root.canonicalize().expect("artifact root").join("WP-KERNEL-012").join("MT-215");
    assert!(dir.starts_with(&scope) && dir != scope);
    assert!(dir.read_dir().unwrap().next().is_none(), "readback directory must be fresh");
    Some(dir)
}

/// Every registered method and its legacy alias, against one host.
pub async fn run(fixture: &dyn Fixture) {
    let mut client = Client::connect(fixture, "conformance-client", "conformance-agent").await;
    let mut peer = Client::connect(fixture, "second-client", "second-agent").await;

    let response = client.send("argus.inspect", json!({}), "not-the-token").await;
    assert_eq!(response["error"]["code"], -32001, "a wrong token");

    let main = client.wait_for_window("main").await;
    assert_keys(
        &main,
        &["window_id", "viewport_id", "title", "epoch", "revision", "snapshot_available", "closing"],
        "list_windows",
    );
    assert_eq!(main["title"], "Handshake");
    assert_eq!(main["epoch"], 1);
    assert_eq!(main["closing"], false);
    assert!(main["viewport_id"].is_string());

    let response = client.call("argus.no_such_method", json!({})).await;
    assert_eq!(response["error"]["code"], -32601, "an unknown method");

    for method in ["argus.inspect", "list_widgets"] {
        let snapshot = client.result(method, json!({})).await;
        let mut expected = SNAPSHOT_KEYS.to_vec();
        expected.push("action_receipts");
        assert_keys(&snapshot, &expected, method);
        assert_eq!(snapshot["viewport"]["source"], "live_window", "{method}");
        let button = node(&snapshot["root"], BUTTON).expect("the button is in the tree");
        assert_eq!(button["role"], "Button");
        assert!(button["actions"].as_array().is_some_and(|actions| actions.contains(&json!("Click"))));
        assert!(shows(&snapshot, STATUS, "clicks: 0"), "{method}");
    }

    inspect(&mut client, "main").await;
    let response = client
        .call("argus.inspect", json!({ "window_id": "main", "expected_revision": u64::MAX }))
        .await;
    assert_eq!(response["error"]["code"], -32602, "a stale revision");

    click(&mut client, "argus.click", "main", "applied").await;
    assert!(shows(&inspect(&mut client, "main").await, STATUS, "clicks: 1"), "the click changed the tree");
    click(&mut peer, "click_widget", "main", "applied").await;
    assert!(shows(&inspect(&mut client, "main").await, STATUS, "clicks: 2"), "the legacy click changed the tree");

    let (_, response) = client
        .on_window("argus.set_value", "main", json!({ "target": FIELD, "value": TYPED }))
        .await;
    let receipt = &response["result"];
    assert_keys(receipt, &RECEIPT_KEYS, "set_value");
    // A visible value without a causal token is never reported as applied.
    assert_eq!(receipt["status"], "indeterminate", "set_value");
    assert_eq!(receipt["observed_value"], TYPED);
    let snapshot = inspect(&mut client, "main").await;
    assert_eq!(node(&snapshot["root"], FIELD).expect("the field is in the tree")["value"], TYPED);
    let (_, response) = client
        .on_window("set_value", "main", json!({ "target": FIELD, "value": FIELD_INITIAL }))
        .await;
    assert_eq!(response["result"]["observed_value"], FIELD_INITIAL, "legacy set_value");

    for (method, target, case) in [
        ("argus.click", DISABLED, "a disabled target"),
        ("argus.click", "conformance.absent", "an unknown target"),
        ("argus.show_context_menu", BUTTON, "an action the target does not offer"),
    ] {
        let (_, response) = client.on_window(method, "main", json!({ "target": target })).await;
        assert_eq!(response["error"]["code"], -32000, "{case}");
    }

    fixture.set_operator_active(true);
    click(&mut client, "argus.click", "main", "rejected").await;
    fixture.set_operator_active(false);
    assert!(shows(&inspect(&mut client, "main").await, STATUS, "clicks: 2"), "Operator input was not overwritten");

    let readback = readback_directory();
    for method in ["argus.screenshot", "screenshot"] {
        let shot = client.result(method, json!({})).await;
        let mut expected = SCOPED_KEYS.to_vec();
        expected.extend([
            "png_base64", "width", "height", "captured_at_utc", "admitted_revision", "publication_revision",
            "captured_revision", "sha256", "viewport_id", "title", "pid",
        ]);
        assert_keys(&shot, &expected, method);
        client.verify_capture(fixture, "main", &shot, readback.as_deref());
        assert_identifies(&shot, &client.window("main").await, method);
        let (width, height) = fixture.capture_size("main");
        assert_eq!(shot["width"], width, "{method}");
        assert_eq!(shot["height"], height, "{method}");
        assert_eq!(shot["captured_revision"], Value::Null, "{method}");
    }

    if let Some(detached) = fixture.detached_window() {
        client.wait_for_window(&detached).await;
        click(&mut client, "argus.click", &detached, "applied").await;
        assert!(shows(&inspect(&mut client, &detached).await, STATUS, "clicks: 1"), "the detached window changed");
        assert!(shows(&inspect(&mut client, "main").await, STATUS, "clicks: 2"), "the main window did not");
        let (_, response) = client.on_window("argus.screenshot", &detached, json!({})).await;
        client.verify_capture(fixture, &detached, &response["result"], readback.as_deref());
        let (width, height) = fixture.capture_size(&detached);
        assert_eq!(response["result"]["width"], width);
        assert_eq!(response["result"]["height"], height);
        assert_identifies(&response["result"], &client.window(&detached).await, "detached screenshot");
    }

    let response = client.call("argus.divider_witness", json!({})).await;
    assert_eq!(response["error"]["code"], -32602, "divider selectors");
    let response = client.call("argus.divider_witness", json!({
        "phase": "finish", "window_id": "main", "window_epoch": main["epoch"],
        "expected_revision": main["revision"], "witness_id": "00000000-0000-0000-0000-000000000000"
    })).await;
    assert_eq!(response["error"]["code"], -32602, "unarmed divider finish");
    assert_eq!(response["error"]["message"], "This connection has no armed divider witness");
    client.cases.extend(peer.cases);
    let cases: Vec<Value> = client.cases.iter().map(|case| serde_json::from_str(case).unwrap()).collect();
    eprintln!("HSK_GPU HP215_CASES {}", json!(cases));
}
