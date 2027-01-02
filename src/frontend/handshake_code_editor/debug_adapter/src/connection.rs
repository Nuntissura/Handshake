use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use handshake_code_editor_helper_process::{FolderTrust, Framing, Helper, Limits, Messages, Program, SendError, Stream as Written};
use handshake_lsp_wire::framing::{read_one_frame, write_message};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use crate::lock;
use crate::protocol::error_text;

/// How long a debugger that is a server may take to say where it listens.
const SERVER_START: Duration = Duration::from_secs(3 * 60);
const CONNECT: Duration = Duration::from_secs(10);
/// How long the last output of a program may take after its debugger has gone.
const LAST_OUTPUT: Duration = Duration::from_secs(1);
/// An answer may wait for a slow program, but not for ever.
const ANSWER: Duration = Duration::from_secs(60);
const DEAF: &str = "the debugger does not listen any more";

/// Where the debugger is.
#[derive(Debug, Clone)]
pub enum Endpoint {
    /// A program that speaks the protocol over its standard streams.
    Program(Program),
    /// A program that listens on a port of this computer and prints that port. Its child sessions use it too.
    Server(Program),
    /// A program that connects to us: it is started with `--connect=<port>` and `--auth-token=<key>`, as CodeLLDB
    /// takes them. What it writes to its own streams is the output of the program that is debugged, which gets the
    /// streams of its debugger. Over [`Program`](Self::Program) that output would stand between the messages.
    CallsBack(Program),
    /// Something that listens already.
    Address(String, u16),
    /// The running server of the parent session. Only for a child session.
    ParentServer,
}

/// A debugger that serves several sessions. It ends when the last of them lets go of it.
pub(crate) struct Server {
    port: u16,
    helper: Helper,
}

impl Server {
    async fn start(program: &Program, trust: &dyn FolderTrust) -> Result<Self, String> {
        let limits = Limits { framing: Framing::Lines, message_bytes: 1024 * 1024, ..Limits::default() };
        let (helper, mut output) = Helper::start(program, &limits, trust).map_err(|error| error.to_string())?;
        let port = async {
            while let Some(line) = output.next().await {
                let line = String::from_utf8_lossy(&line);
                if let Some(port) = line.trim_end().rsplit_once(':').and_then(|(_, port)| port.parse().ok()) {
                    return Some(port);
                }
            }
            None
        };
        match tokio::time::timeout(SERVER_START, port).await {
            Ok(Some(port)) => Ok(Self { port, helper }),
            Ok(None) => Err(format!("the debugger did not start: {}", helper.ended().await.stderr.trim())),
            Err(_) => Err("the debugger did not start in time".to_owned()),
        }
    }
}

pub(crate) enum Incoming {
    Event { name: String, body: Value },
    Request { seq: i64, command: String, arguments: Value },
}

enum Stream {
    Program(Helper),
    Socket { messages: mpsc::Sender<Value>, server: Option<Arc<Server>> },
    /// `None` after the goodbye.
    CalledBack { messages: Mutex<Option<mpsc::Sender<Value>>>, helper: Helper },
}

type Answers = HashMap<i64, oneshot::Sender<Result<Value, String>>>;

/// One conversation with a debugger.
pub(crate) struct Connection {
    stream: Stream,
    last_seq: Mutex<i64>,
    /// `None` after the debugger went away: nothing will be answered any more.
    waiting: Arc<Mutex<Option<Answers>>>,
}

impl Connection {
    /// The receiver ends when the debugger goes away.
    pub(crate) async fn open(
        endpoint: &Endpoint,
        parent: Option<Arc<Server>>,
        project: &Path,
        trust: &dyn FolderTrust,
    ) -> Result<(Self, mpsc::Receiver<Incoming>), String> {
        // A helper program asks this itself. An address has nobody else who asks.
        if !trust.is_trusted(project) {
            return Err(format!("the folder {} is not trusted", project.display()));
        }
        let (events, incoming) = mpsc::channel(256);
        let waiting = Arc::new(Mutex::new(Some(Answers::new())));
        let (host, server) = match endpoint {
            Endpoint::Program(program) => {
                let limits = Limits::default();
                let (helper, mut messages) = Helper::start(program, &limits, trust).map_err(|error| error.to_string())?;
                let answers = Arc::clone(&waiting);
                tokio::spawn(async move {
                    while let Some(message) = messages.next().await {
                        // A text that is no JSON is not for us.
                        if let Ok(message) = serde_json::from_slice(&message) {
                            route(message, &answers, &events).await;
                        }
                    }
                    lock(&answers).take();
                });
                return Ok((Self { stream: Stream::Program(helper), last_seq: Mutex::new(0), waiting }, incoming));
            }
            Endpoint::CallsBack(program) => {
                let (helper, output, socket) = called_back(program, trust).await?;
                let (gone, debugger_gone) = oneshot::channel();
                tokio::spawn(pass_output(output, events.clone(), debugger_gone));
                let messages = talk(socket, Arc::clone(&waiting), events, Some(gone));
                let stream = Stream::CalledBack { messages: Mutex::new(Some(messages)), helper };
                return Ok((Self { stream, last_seq: Mutex::new(0), waiting }, incoming));
            }
            Endpoint::Server(program) => ("127.0.0.1", Some(Arc::new(Server::start(program, trust).await?))),
            Endpoint::ParentServer => {
                ("127.0.0.1", Some(parent.ok_or("the debugger of the parent session has ended")?))
            }
            Endpoint::Address(host, _) => (host.as_str(), None),
        };
        let port = match (endpoint, &server) {
            (Endpoint::Address(_, port), _) => *port,
            (_, Some(server)) => server.port,
            (_, None) => return Err("the debugger has no address".to_owned()),
        };
        let socket = connect(host, port).await.map_err(|error| format!("no debugger at {host}:{port}: {error}"))?;
        let messages = talk(BufReader::new(socket), Arc::clone(&waiting), events, None);
        Ok((Self { stream: Stream::Socket { messages, server }, last_seq: Mutex::new(0), waiting }, incoming))
    }

    pub(crate) fn server(&self) -> Option<Arc<Server>> {
        match &self.stream {
            Stream::Socket { server, .. } => server.clone(),
            Stream::Program(_) | Stream::CalledBack { .. } => None,
        }
    }

    /// What is known about the trouble of the debugger: its exit code, and the last text it wrote.
    pub(crate) fn last_words(&self) -> String {
        let helper = match &self.stream {
            Stream::Program(helper) | Stream::CalledBack { helper, .. } => helper,
            Stream::Socket { server: Some(server), .. } => &server.helper,
            Stream::Socket { server: None, .. } => return String::new(),
        };
        let code = match helper.end().and_then(|end| end.code) {
            None | Some(0) => String::new(),
            // Windows tells of a crash with such a number, and it is known by its hexadecimal form.
            Some(code @ ..0) => format!("its exit code is 0x{code:08X}\n"),
            Some(code) => format!("its exit code is {code}\n"),
        };
        code + &helper.stderr()
    }

    /// Sends a request now; the future waits for the answer. Requests leave in the order of the calls.
    pub(crate) fn request(
        &self,
        command: &str,
        arguments: Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send + 'static {
        self.request_within(command, arguments, ANSWER)
    }

    pub(crate) fn request_within(
        &self,
        command: &str,
        arguments: Value,
        time: Duration,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send + 'static {
        let (answer, answered) = oneshot::channel();
        let mut message = json!({ "type": "request", "command": command });
        if !arguments.is_null() {
            message["arguments"] = arguments;
        }
        let sent = self.send(message, Some(answer));
        let (command, waiting) = (command.to_owned(), Arc::clone(&self.waiting));
        async move {
            let seq = sent?;
            match tokio::time::timeout(time, answered).await {
                Ok(Ok(answer)) => answer,
                Ok(Err(_)) => Err("the debugger has ended".to_owned()),
                Err(_) => {
                    lock(&waiting).as_mut().and_then(|waiting| waiting.remove(&seq));
                    Err(format!("the debugger did not answer to {command}"))
                }
            }
        }
    }

    /// Answers a request of the debugger.
    pub(crate) fn respond(&self, seq: i64, command: &str, result: Result<Value, String>) {
        let mut message = json!({ "type": "response", "request_seq": seq, "command": command, "success": result.is_ok() });
        match result {
            Ok(body) => message["body"] = body,
            Err(text) => message["message"] = text.into(),
        }
        // When it has ended, nobody waits for this.
        let _ = self.send(message, None);
    }

    fn send(&self, mut message: Value, answer: Option<oneshot::Sender<Result<Value, String>>>) -> Result<i64, String> {
        // Held until the message is on its way, so that numbers and messages have one order.
        let mut last = lock(&self.last_seq);
        *last += 1;
        message["seq"] = (*last).into();
        if let Some(answer) = answer {
            lock(&self.waiting).as_mut().ok_or("the debugger has ended")?.insert(*last, answer);
        }
        let sent = match &self.stream {
            Stream::Program(helper) => {
                let bytes = serde_json::to_vec(&message).map_err(|error| error.to_string())?;
                helper.send(bytes).map_err(|error: SendError| error.to_string())
            }
            Stream::Socket { messages, .. } => messages.try_send(message).map_err(|_| DEAF.to_owned()),
            Stream::CalledBack { messages, .. } => {
                let messages = lock(messages);
                messages.as_ref().and_then(|messages| messages.try_send(message).ok()).ok_or_else(|| DEAF.to_owned())
            }
        };
        if sent.is_err() {
            lock(&self.waiting).as_mut().and_then(|waiting| waiting.remove(&*last));
        }
        sent.map(|()| *last)
    }

    /// Ends the debugger and what it started. A server stays for its other sessions.
    pub(crate) async fn close(self: Arc<Self>, grace: Duration) {
        match &self.stream {
            Stream::Program(helper) => helper.stop(grace).await,
            Stream::CalledBack { messages, helper } => {
                // This closes the connection, and the debugger ends with it.
                lock(messages).take();
                helper.stop(grace).await
            }
            Stream::Socket { .. } => return,
        };
    }
}

async fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    let socket = tokio::time::timeout(CONNECT, TcpStream::connect((host, port))).await??;
    socket.set_nodelay(true)?;
    Ok(socket)
}

/// Starts the debugger and waits until it has connected and shown the key, so that no other program can take its place.
async fn called_back(program: &Program, trust: &dyn FolderTrust) -> Result<(Helper, Messages, BufReader<TcpStream>), String> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|error| error.to_string())?;
    let port = listener.local_addr().map_err(|error| error.to_string())?.port();
    let key = uuid::Uuid::new_v4().simple().to_string();
    let program = program.clone().args([format!("--connect={port}"), format!("--auth-token={key}")]);
    let limits = Limits { framing: Framing::Lines, live_stderr: true, ..Limits::default() };
    let (helper, output) = Helper::start(&program, &limits, trust).map_err(|error| error.to_string())?;
    let header = format!("Auth-Token: {key}");
    let connected = async {
        loop {
            let Ok((socket, _)) = listener.accept().await else { continue };
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            // Another program that connects and says nothing must not hold up the debugger for long.
            let read = tokio::time::timeout(Duration::from_secs(2), (&mut socket).take(256).read_line(&mut line)).await;
            if matches!(read, Ok(Ok(_))) && line.trim_end() == header && socket.get_ref().set_nodelay(true).is_ok() {
                return socket;
            }
        }
    };
    let result = tokio::select! {
        socket = tokio::time::timeout(SERVER_START, connected) => socket.map_err(|_| "the debugger did not start in time".to_owned()),
        end = helper.ended() => Err(format!("the debugger did not start: {}", end.stderr.trim())),
    };
    result.map(|socket| (helper, output, socket))
}

/// Carries messages both ways. Dropping the sender ends the writer, which closes the connection; the debugger then
/// closes its side. `gone` is dropped when it has.
fn talk(
    socket: BufReader<TcpStream>,
    answers: Arc<Mutex<Option<Answers>>>,
    events: mpsc::Sender<Incoming>,
    gone: Option<oneshot::Sender<()>>,
) -> mpsc::Sender<Value> {
    let (mut read, mut write) = tokio::io::split(socket);
    let (messages, mut outgoing) = mpsc::channel::<Value>(256);
    tokio::spawn(async move {
        while let Some(message) = outgoing.recv().await {
            if write_message(&mut write, &message).await.is_err() {
                return;
            }
        }
        // It may be closed already.
        let _ = write.shutdown().await;
    });
    tokio::spawn(async move {
        while let Some(message) = read_one_frame(&mut read).await {
            route(message, &answers, &events).await;
        }
        lock(&answers).take();
        drop(gone);
    });
    messages
}

/// Shows what the program writes as if the debugger had told it.
async fn pass_output(mut output: Messages, events: mpsc::Sender<Incoming>, debugger_gone: oneshot::Receiver<()>) {
    let pass = async {
        while let Some((stream, line)) = output.next_marked().await {
            let category = match stream {
                Written::Stdout => "stdout",
                Written::Stderr => "stderr",
            };
            let text = String::from_utf8_lossy(&line) + "\n";
            let event = Incoming::Event { name: "output".to_owned(), body: json!({ "category": category, "output": text }) };
            if events.send(event).await.is_err() {
                return;
            }
        }
    };
    let end = async {
        // It is dropped, never sent.
        let _ = debugger_gone.await;
        tokio::time::sleep(LAST_OUTPUT).await;
    };
    tokio::select! {
        () = pass => {}
        () = end => {}
    }
}

async fn route(mut message: Value, answers: &Mutex<Option<Answers>>, events: &mpsc::Sender<Incoming>) {
    let text = |message: &Value, name: &str| message[name].as_str().unwrap_or_default().to_owned();
    let incoming = match message["type"].as_str() {
        Some("response") => {
            let answer = message["request_seq"]
                .as_i64()
                .and_then(|seq| lock(answers).as_mut().and_then(|waiting| waiting.remove(&seq)));
            if let Some(answer) = answer {
                let result = if message["success"].as_bool() == Some(true) {
                    Ok(message["body"].take())
                } else {
                    Err(error_text(&message))
                };
                // The one who asked may have stopped waiting.
                let _ = answer.send(result);
            }
            return;
        }
        Some("event") => Incoming::Event { name: text(&message, "event"), body: message["body"].take() },
        Some("request") => Incoming::Request {
            seq: message["seq"].as_i64().unwrap_or_default(),
            command: text(&message, "command"),
            arguments: message["arguments"].take(),
        },
        _ => return,
    };
    // The session has ended when nobody takes this.
    let _ = events.send(incoming).await;
}
