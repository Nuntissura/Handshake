//! One connection to one running server: requests, notifications, and what the server asks or tells.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use handshake_code_editor_helper_process::{Helper, Messages};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::watch::RequestWatch;

/// So many requests in a row without an answer, while the server said nothing at all, and it counts as stuck.
const SILENT_REQUESTS: u32 = 3;

/// Unique in this process: the watcher program tells requests of different servers apart by it.
static NEXT_ID: AtomicI64 = AtomicI64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RequestError {
    /// The server has ended, or takes no more messages.
    Ended,
    TooLong,
    Refused { code: i64, message: String },
}

type Answer = Result<Value, RequestError>;

/// What a server sends by itself.
pub(crate) enum FromServer {
    Request { id: Value, method: String, params: Value },
    Notification { method: String, params: Value },
}

pub(crate) struct Connection {
    helper: Helper,
    waiting: Mutex<HashMap<i64, oneshot::Sender<Answer>>>,
    heard: AtomicU64,
    silent: AtomicU32,
    closed: AtomicBool,
}

impl Connection {
    /// `on_message` runs on the reading task, in the order of arrival, and must not block. `on_end` runs once.
    pub(crate) fn new(
        helper: Helper,
        mut messages: Messages,
        on_message: impl Fn(&Arc<Self>, FromServer) + Send + 'static,
        on_end: impl FnOnce() + Send + 'static,
    ) -> Arc<Self> {
        let connection = Arc::new(Self {
            helper,
            waiting: Mutex::default(),
            heard: AtomicU64::new(0),
            silent: AtomicU32::new(0),
            closed: AtomicBool::new(false),
        });
        let weak: Weak<Self> = Arc::downgrade(&connection);
        tokio::spawn(async move {
            while let Some(message) = messages.next().await {
                let Some(connection) = weak.upgrade() else { break };
                connection.heard.fetch_add(1, Ordering::AcqRel);
                connection.silent.store(0, Ordering::Release);
                // Something that is no JSON is skipped: the frames themselves are still in order.
                if let Ok(message) = serde_json::from_slice(&message) {
                    connection.take_in(message, &on_message);
                }
            }
            if let Some(connection) = weak.upgrade() {
                // Whoever waits hears at once that no answer comes. The flag is set under the lock, so that no
                // request can register after this.
                let mut waiting = lock(&connection.waiting);
                connection.closed.store(true, Ordering::Release);
                waiting.clear();
            }
            on_end();
        });
        connection
    }

    fn take_in(self: &Arc<Self>, mut message: Value, on_message: &impl Fn(&Arc<Self>, FromServer)) {
        let method = match message.get_mut("method").map(Value::take) {
            Some(Value::String(method)) => Some(method),
            _ => None,
        };
        let id = message.get_mut("id").map(Value::take);
        let params = message.get_mut("params").map(Value::take).unwrap_or_default();
        match (method, id) {
            (Some(method), Some(id)) => on_message(self, FromServer::Request { id, method, params }),
            (Some(method), None) => on_message(self, FromServer::Notification { method, params }),
            (None, Some(id)) => {
                let id = id.as_i64().or_else(|| id.as_str()?.parse().ok());
                let waiting = id.and_then(|id| lock(&self.waiting).remove(&id));
                if let Some(waiting) = waiting {
                    let _ = waiting.send(answer(message));
                }
            }
            (None, None) => {}
        }
    }

    /// Its output has ended: no answer comes any more.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn helper(&self) -> &Helper {
        &self.helper
    }

    /// Dropping the future cancels the request at the server. A slow request never ends the server; only one that
    /// says nothing at all during several requests is ended.
    pub(crate) async fn request(&self, method: &str, params: Value, limit: Duration) -> Answer {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (sender, answer) = oneshot::channel();
        {
            let mut waiting = lock(&self.waiting);
            if self.is_closed() {
                return Err(RequestError::Ended);
            }
            waiting.insert(id, sender);
        }
        let mut running = Running { connection: self, id, done: false };
        let heard = self.heard.load(Ordering::Acquire);
        let _watch = RequestWatch::new(self.helper.pid(), id, limit);
        let mut message = json!({ "jsonrpc": "2.0", "id": id, "method": method });
        add_params(&mut message, params);
        if !self.send(&message) {
            running.done = true;
            lock(&self.waiting).remove(&id);
            return Err(RequestError::Ended);
        }
        match tokio::time::timeout(limit, answer).await {
            Ok(answer) => {
                running.done = true;
                answer.unwrap_or(Err(RequestError::Ended))
            }
            Err(_) => {
                if self.heard.load(Ordering::Acquire) == heard
                    && self.silent.fetch_add(1, Ordering::AcqRel) + 1 >= SILENT_REQUESTS
                {
                    self.helper.end_stuck();
                }
                Err(RequestError::TooLong)
            }
        }
    }

    pub(crate) fn notify(&self, method: &str, params: Value) -> bool {
        let mut message = json!({ "jsonrpc": "2.0", "method": method });
        add_params(&mut message, params);
        self.send(&message)
    }

    pub(crate) fn answer(&self, id: Value, result: Result<Value, (i64, &str)>) {
        let message = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
            }
        };
        self.send(&message);
    }

    fn send(&self, message: &Value) -> bool {
        self.helper.send(message.to_string().into_bytes()).is_ok()
    }
}

struct Running<'a> {
    connection: &'a Connection,
    id: i64,
    done: bool,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if !self.done && lock(&self.connection.waiting).remove(&self.id).is_some() {
            self.connection.notify("$/cancelRequest", json!({ "id": self.id }));
        }
    }
}

/// The protocol knows no `null` here.
fn add_params(message: &mut Value, params: Value) {
    if !params.is_null() {
        message["params"] = params;
    }
}

fn answer(mut message: Value) -> Answer {
    match message.get_mut("error").map(Value::take) {
        None | Some(Value::Null) => Ok(message.get_mut("result").map(Value::take).unwrap_or_default()),
        Some(error) => Err(RequestError::Refused {
            code: error["code"].as_i64().unwrap_or_default(),
            message: error["message"].as_str().unwrap_or("the server gave no reason").to_owned(),
        }),
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
