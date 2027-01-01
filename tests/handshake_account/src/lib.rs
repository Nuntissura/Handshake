//! A small local backend, and a person who signs in to it.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use handshake_app_state_session::{Action, AuthenticatedContext, SignIn};
use serde_json::{json, Value};

pub const CHANNEL: &str = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0";
pub const KEY: &str = "5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e";

/// A server on this computer that records what it receives, word for word.
pub struct Server {
    pub address: String,
    received: Arc<Mutex<Vec<String>>>,
}

impl Server {
    /// `answer` gets the whole request and returns the whole response.
    pub fn start(answer: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = received.clone();
        let answer = Arc::new(answer);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, answer) = (log.clone(), answer.clone());
                std::thread::spawn(move || {
                    let request = read(&stream);
                    log.lock().unwrap().push(request.clone());
                    let _ = (&stream).write_all(answer(&request).as_bytes());
                });
            }
        });
        Self { address, received }
    }

    pub fn received(&self) -> Vec<String> {
        self.received.lock().unwrap().clone()
    }

    pub fn wait_for(&self, part: &str) {
        for _ in 0..500 {
            if self.received().iter().any(|request| request.contains(part)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the backend never received {part}");
    }
}

fn read(mut stream: &TcpStream) -> String {
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut bytes = Vec::new();
    let mut part = [0; 4096];
    while let Ok(count @ 1..) = stream.read(&mut part) {
        bytes.extend_from_slice(&part[..count]);
        let text = String::from_utf8_lossy(&bytes);
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| value.trim().parse().unwrap());
            if body.len() >= length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub fn ok(body: Value) -> String {
    let body = body.to_string();
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

pub fn time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// What the backend answers to a login. `person` is part of every identity.
pub fn session(person: &str, issued: DateTime<Utc>, minutes: u32, expires: DateTime<Utc>) -> Value {
    json!({
        "schema_version": "hsk.authenticated_session@1",
        "account_id": format!("account-{person}"),
        "principal_id": format!("principal-{person}"),
        "session_id": format!("session-{person}"),
        "access_space_id": format!("space-{person}"),
        "session_token": KEY,
        "lifetime": {"mode": "fixed", "minutes": minutes},
        "issued_at": time(issued),
        "expires_at": time(expires),
        "ended": false,
    })
}

/// An hour from now, asked for as an hour.
pub fn one_hour(person: &str) -> Value {
    let now = Utc::now();
    session(person, now, 60, now + chrono::Duration::minutes(60))
}

/// A backend at which a login succeeds and gives `session`. Everything else goes to `other`.
pub fn backend(
    session: impl Fn() -> Value + Send + Sync + 'static,
    other: impl Fn(&str) -> String + Send + Sync + 'static,
) -> Server {
    Server::start(move |request| {
        if request.starts_with("POST /authority/login ") {
            ok(json!({"account_id": "a", "principal_id": "p", "access_space_id": "s", "token": "t"}))
        } else if request.starts_with("POST /authority/session ") {
            ok(session())
        } else {
            other(request)
        }
    })
}

pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
}

/// Carries out one action from begin to end, as a host does it.
pub fn act(sign_in: &mut SignIn, runtime: &tokio::runtime::Runtime, backend: &str, action: Action) {
    let job = sign_in.begin(action, backend, CHANNEL.to_owned()).expect("the action must start");
    runtime.block_on(handshake_backend_account::run(job));
    sign_in.update(true);
}

pub fn logged_in(runtime: &tokio::runtime::Runtime, backend: &str) -> (SignIn, Arc<AuthenticatedContext>) {
    let mut sign_in = SignIn::default();
    sign_in.account_name = "name".to_owned();
    sign_in.password = "a long password".to_owned();
    act(&mut sign_in, runtime, backend, Action::LogIn);
    let context = sign_in.context().unwrap_or_else(|| panic!("no login: {:?}", sign_in.error())).clone();
    (sign_in, context)
}
