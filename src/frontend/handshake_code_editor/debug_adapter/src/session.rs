use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use handshake_code_editor_helper_process::Hidden;
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};
use tokio::sync::watch;

use crate::adapters::LLDB_TYPES;
use crate::attach::Target;
use crate::breakpoints::Changes;
use crate::connection::{Connection, Incoming};
use crate::debugger::Shared;
use crate::protocol::{Completion, Source, WireBreakpoints, WireDataInfo, WireScopes, WireStack, WireThreads, WireValue, WireVariables};
use crate::state::{EntryKind, Focus, Frame, Phase, SessionState};
use crate::values::{Children, Node, NodeId};
use crate::{lock, Endpoint};

/// Starting may wait for a program that loads slowly, or for a person who types a password in a terminal.
const START: Duration = Duration::from_secs(10 * 60);
/// How long each step of ending may take. After that the debugger is ended.
const GOODBYE: Duration = Duration::from_secs(5);
const FRAMES: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(pub u64);

/// A program to debug.
#[derive(Debug, Clone)]
pub struct StartRequest {
    pub name: String,
    /// The `type` of the launch configuration, such as `lldb`. Exception settings are kept by it.
    pub adapter: String,
    /// Connect to a program that runs already, instead of starting one.
    pub attach: bool,
    /// The launch configuration with its variables filled in; the debugger gets it as it is.
    pub configuration: Map<String, Value>,
    /// Hidden answers in the configuration: what the debugger tells of them is shown with dots.
    pub hidden: Hidden,
    pub endpoint: Endpoint,
    /// The project folder that the person must trust.
    pub project: PathBuf,
    /// Only run it: breakpoints do nothing.
    pub without_debugging: bool,
    /// Sessions with the same number end together.
    pub end_with: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Over,
    Into,
    Out,
    /// Only when the debugger can: [`supports_step_back`](crate::Capabilities::supports_step_back).
    Back,
}

impl Step {
    pub(crate) fn command(self) -> &'static str {
        match self {
            Self::Over => "next",
            Self::Into => "stepIn",
            Self::Out => "stepOut",
            Self::Back => "stepBack",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    Stop,
    Restart,
    /// Without waiting for anyone.
    Force,
}

#[derive(Debug, Clone, Default)]
struct Signals {
    initialized: bool,
    terminated: bool,
    /// The debugger wants to start again, with this.
    again: Option<Value>,
    closed: bool,
    ask: Option<Ask>,
}

pub struct Session {
    id: SessionId,
    parent: Option<Arc<Session>>,
    request: StartRequest,
    shared: Arc<Shared>,
    state: Mutex<SessionState>,
    connection: Mutex<Option<Arc<Connection>>>,
    signals: watch::Sender<Signals>,
    /// What this debugger has not heard yet. `None` until it may be told.
    unsent: Mutex<Option<Changes>>,
    /// One at a time, so that the last answer belongs to the last request.
    sending: tokio::sync::Mutex<()>,
}

type Current = Arc<Connection>;

impl Session {
    pub(crate) fn new(id: SessionId, parent: Option<Arc<Session>>, request: StartRequest, shared: Arc<Shared>) -> Self {
        Self {
            id,
            parent,
            request,
            shared,
            state: Mutex::default(),
            connection: Mutex::new(None),
            signals: watch::Sender::default(),
            unsent: Mutex::new(None),
            sending: tokio::sync::Mutex::new(()),
        }
    }

    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The session whose program started this one.
    pub fn parent(&self) -> Option<SessionId> {
        self.parent.as_ref().map(|parent| parent.id)
    }

    pub fn request(&self) -> &StartRequest {
        &self.request
    }

    /// Reads what the screen shows. Do not call the session from within.
    pub fn read<R>(&self, read: impl FnOnce(&SessionState) -> R) -> R {
        read(&lock(&self.state))
    }

    pub fn has_ended(&self) -> bool {
        self.read(|state| state.phase == Phase::Ended)
    }

    /// Lets the program go on.
    pub fn resume(self: &Arc<Self>) {
        self.control("continue", |thread| json!({ "threadId": thread }));
    }

    pub fn step(self: &Arc<Self>, step: Step) {
        self.control(step.command(), |thread| json!({ "threadId": thread }));
    }

    pub fn pause(self: &Arc<Self>) {
        let Some(connection) = self.connection() else { return };
        // A debugger without threads yet stops everything for any number.
        let thread = self.read(|state| state.focus.map(|focus| focus.thread).or(state.threads.first().map(|thread| thread.id)));
        let paused = connection.request("pause", json!({ "threadId": thread.unwrap_or(0) }));
        self.report(paused);
    }

    /// Runs on and stops at this line, which needs no breakpoint.
    pub fn run_to(self: &Arc<Self>, file: &Path, line: usize) {
        self.shared.change_breakpoints(|points| points.add_once(self.id, file, line));
        let session = Arc::clone(self);
        self.shared.runtime.spawn(async move {
            session.send_breakpoints().await;
            session.resume();
        });
    }

    /// Begins the shown function again.
    pub fn restart_frame(self: &Arc<Self>) {
        let frame = self.read(|state| state.focused_frame().map(|frame| frame.id));
        if let Some(frame) = frame {
            self.control("restartFrame", |_| json!({ "frameId": frame }));
        }
    }

    /// Ends the program; of a program it was attached to, only the debugging. A second call does not wait any more.
    pub fn stop(&self) {
        self.ask(Ask::Stop);
    }

    pub fn restart(self: &Arc<Self>) {
        let connection = self.connection().filter(|_| self.read(|state| state.can.supports_restart_request && state.phase == Phase::Active));
        match connection {
            Some(connection) => {
                let restarted = connection.request("restart", json!({ "arguments": self.request.configuration }));
                self.report(restarted);
            }
            None => self.ask(Ask::Restart),
        }
    }

    /// Shows another thread or another call.
    pub fn focus(self: &Arc<Self>, focus: Focus) {
        let changed = self.update(|state| {
            let known = state.thread(focus.thread).is_some_and(|thread| thread.stop.is_some());
            if known {
                state.focus = Some(focus);
                state.view += 1;
            }
            known
        });
        if changed {
            let session = Arc::clone(self);
            self.shared.runtime.spawn(async move {
                let has_frames = session.read(|state| state.thread(focus.thread).is_some_and(|thread| !thread.frames.is_empty()));
                if !has_frames {
                    session.load_frames(focus.thread).await;
                }
                session.load_values().await;
                session.follow_disassembly().await;
            });
        }
    }

    /// Fetches the call stack of a thread, or the next part of it.
    pub fn more_frames(self: &Arc<Self>, thread: i64) {
        let session = Arc::clone(self);
        self.shared.runtime.spawn(async move { session.load_frames(thread).await });
    }

    /// Shows what is in a value.
    pub fn open(self: &Arc<Self>, id: &str) {
        let Some(connection) = self.connection() else { return };
        let (fetch, view) = self.update(|state| (state.values.begin_open(id), state.view));
        let Some(fetch) = fetch else {
            // The parts of a long list are there at once.
            return self.open_again(self.read(|state| match state.values.get(id).map(|node| &node.children) {
                Some(Children::Open(children)) => children.clone(),
                _ => Vec::new(),
            }));
        };
        let mut arguments = json!({ "variablesReference": fetch.reference });
        if let Some((filter, start, count)) = fetch.filter {
            arguments["filter"] = filter.into();
            if count > 0 {
                (arguments["start"], arguments["count"]) = (start.into(), count.into());
            }
        }
        let answer = connection.request("variables", arguments);
        let (session, id) = (Arc::clone(self), id.to_owned());
        self.shared.runtime.spawn(async move {
            let fetched = typed::<WireVariables>(answer.await).map(|answer| answer.variables);
            let again = session.update(|state| {
                // A value in the console stays; the others belong to one stop.
                if state.view != view && !id.starts_with("console/") {
                    return Vec::new();
                }
                state.values.add_children(&id, fetched)
            });
            if fetch.lazy {
                return;
            }
            session.open_again(again);
        });
    }

    pub fn close(&self, id: &str) {
        self.update(|state| state.values.close(id));
    }

    fn open_again(self: &Arc<Self>, ids: Vec<NodeId>) {
        for id in ids {
            if self.read(|state| state.values.is_open(&id)) {
                self.open(&id);
            }
        }
    }

    /// Changes a variable of the stopped program.
    pub async fn set_value(self: &Arc<Self>, id: &str, value: &str) -> Result<(), String> {
        let connection = self.connection().ok_or("nothing is being debugged")?;
        let (node, can, frame) = self.read(|state| {
            (state.values.get(id).cloned(), state.can.clone(), state.focused_frame().map(|frame| frame.id))
        });
        let node = node.ok_or("this value is gone")?;
        if node.container > 0 && can.supports_set_variable {
            let arguments = json!({ "variablesReference": node.container, "name": node.name, "value": value });
            connection.request("setVariable", arguments).await?;
        } else if let (Some(expression), true) = (&node.expression, can.supports_set_expression) {
            let arguments = json!({ "expression": expression, "value": value, "frameId": frame });
            connection.request("setExpression", crate::breakpoints::without_nulls(arguments)).await?;
        } else {
            return Err("this debugger cannot change this value".to_owned());
        }
        self.show_again().await;
        Ok(())
    }

    /// The value under the mouse. It can be opened like any other; the next one takes its place.
    pub async fn hover(self: &Arc<Self>, expression: &str) -> Option<NodeId> {
        let (can, view) = self.read(|state| (state.can.supports_evaluate_for_hovers, state.view));
        if !self.read(SessionState::is_stopped) {
            return None;
        }
        if !can {
            return self.read(|state| find_variable(state, expression));
        }
        let value = self.evaluate(expression, "hover").await.ok()?;
        self.update(|state| {
            let same = state.view == view;
            if same {
                state.values.remove("hover");
                state.values.insert("hover".to_owned(), with_name(value, expression));
            }
            same.then(|| "hover".to_owned())
        })
    }

    /// Runs what the person typed in the debug console.
    pub fn run_in_console(self: &Arc<Self>, text: &str) {
        self.write(EntryKind::Input, text, None, None);
        self.shared.typed_in_console(text);
        let (session, text) = (Arc::clone(self), text.to_owned());
        self.shared.runtime.spawn(async move {
            match session.evaluate(&text, "repl").await {
                Ok(value) => {
                    let result = value.value.clone();
                    let id = session.update(|state| {
                        let number = state.console.entries().next_back().map_or(0, |entry| entry.id);
                        let id = format!("console/{number}/{text}");
                        state.values.insert(id.clone(), with_name(value, &text));
                        id
                    });
                    session.write(EntryKind::Result, &result, None, Some(id));
                }
                Err(error) => session.write(EntryKind::Error, &error, None, None),
            }
            // It may have changed a variable.
            session.show_again().await;
        });
    }

    /// The whole value as text for the clipboard. What is shown may be shortened.
    pub async fn text_to_copy(&self, id: &str) -> Option<String> {
        let (node, can) = self.read(|state| (state.values.get(id).cloned(), state.can.supports_clipboard_context));
        let node = node?;
        if let Some(expression) = node.expression.as_ref().filter(|_| can) {
            if let Ok(whole) = self.evaluate(expression, "clipboard").await {
                return Some(whole.value);
            }
        }
        Some(node.value)
    }

    pub fn clear_console(&self) {
        self.update(|state| {
            for id in state.console.clear() {
                state.values.remove(&id);
            }
        });
    }

    /// Suggestions for the text in the debug console. `column` counts UTF-16 units from 0.
    pub async fn complete(&self, text: &str, column: usize) -> Vec<Completion> {
        let Some(connection) = self.connection().filter(|_| self.read(|state| state.can.supports_completions_request)) else {
            return Vec::new();
        };
        let frame = self.read(|state| state.focused_frame().map(|frame| frame.id));
        let arguments = json!({ "text": text, "column": column + 1, "frameId": frame });
        let answer = connection.request("completions", crate::breakpoints::without_nulls(arguments)).await;
        answer.ok().and_then(|mut answer| serde_json::from_value(answer["targets"].take()).ok()).unwrap_or_default()
    }

    /// The columns of a line where a breakpoint can stand.
    pub async fn breakpoint_columns(&self, file: &Path, line: usize) -> Vec<usize> {
        let Some(connection) =
            self.connection().filter(|_| self.read(|state| state.can.supports_breakpoint_locations_request))
        else {
            return Vec::new();
        };
        let arguments = json!({ "source": file_source(file), "line": line + 1 });
        let answer = connection.request("breakpointLocations", arguments).await.unwrap_or_default();
        let places = answer["breakpoints"].as_array().into_iter().flatten();
        places
            .filter(|place| place["line"].as_u64() == Some(line as u64 + 1))
            .filter_map(|place| place["column"].as_i64().and_then(crate::breakpoints::from_wire))
            .collect()
    }

    /// Stops when this variable is used in memory. `access` is `read`, `write` or `readWrite`.
    pub async fn stop_on_access(&self, id: &str, access: &str) -> Result<(), String> {
        let connection = self.connection().ok_or("nothing is being debugged")?;
        let (node, can, frame) = self.read(|state| {
            let can = state.can.supports_data_breakpoints;
            (state.values.get(id).cloned(), can, state.focused_frame().map(|frame| frame.id))
        });
        let node = node.ok_or("this value is gone")?;
        if !can {
            return Err("this debugger cannot watch memory".to_owned());
        }
        let arguments = if node.container > 0 {
            json!({ "variablesReference": node.container, "name": node.name })
        } else {
            json!({ "name": node.expression.unwrap_or(node.name), "frameId": frame })
        };
        let info: WireDataInfo = typed(connection.request("dataBreakpointInfo", arguments).await)?;
        let data_id = info.data_id.ok_or(info.description.clone())?;
        if !info.access_types.is_empty() && !info.access_types.iter().any(|known| known == access) {
            return Err(format!("this debugger cannot stop on {access} here"));
        }
        let access = (!info.access_types.is_empty()).then(|| access.to_owned());
        self.shared.change_breakpoints(|points| points.add_data(self.id, data_id, info.description, access));
        Ok(())
    }

    /// The text of a source that is not a file.
    pub async fn source_text(&self, source: &Source) -> Result<String, String> {
        let connection = self.connection().ok_or("nothing is being debugged")?;
        let arguments = json!({ "source": source, "sourceReference": source.source_reference.unwrap_or(0) });
        let answer = connection.request("source", arguments).await?;
        Ok(answer["content"].as_str().unwrap_or_default().to_owned())
    }

    // From here on: the life of a session.

    pub(crate) async fn run(self: Arc<Self>) {
        let mut again = None;
        // What the person allowed also counts for a restart, as long as it is the same process.
        let mut allowed = None;
        let failure = loop {
            match self.run_once(again, &mut allowed).await {
                Ok(Some(with)) => again = Some(with),
                Ok(None) => break None,
                Err(failure) => break Some(self.request.hidden.cover(&failure).into_owned()),
            }
            // The console stays readable over a restart.
            self.update(|state| {
                let console = std::mem::take(&mut state.console);
                *state = SessionState {
                    console,
                    // Stays open, and is filled at the next stop.
                    disassembly: state.disassembly.take().map(|_| Default::default()),
                    memory_version: state.memory_version + 1,
                    stops: state.stops + 1,
                    view: state.view + 1,
                    ..SessionState::default()
                };
            });
        };
        if let Some(failure) = &failure {
            self.write(EntryKind::Error, failure, None, None);
        }
        self.update(|state| {
            state.phase = Phase::Ended;
            state.failure = failure;
            state.threads.clear();
            state.scopes.clear();
            state.progress.clear();
            state.focus = None;
        });
        self.shared.session_ended(&self);
    }

    /// Returns what to start again with, or `None` when it is over.
    async fn run_once(self: &Arc<Self>, again: Option<Value>, allowed: &mut Option<Target>) -> Result<Option<Value>, String> {
        self.signals.send_modify(|signals| {
            // A wish to stop that came between two runs still counts.
            let ask = signals.ask.filter(|ask| *ask != Ask::Restart);
            *signals = Signals { ask, ..Signals::default() };
        });
        let mut configuration = self.request.configuration.clone();
        // What a debugged program starts belongs to it, so only the first one is a question.
        if self.request.attach && self.parent.is_none() {
            let target = Target::of(&mut configuration, &self.request.endpoint)?;
            if allowed.as_ref() != Some(&target) {
                tokio::select! {
                    yes = target.is_allowed(&*self.shared.host, self.id, &self.request.name) => yes?,
                    () = self.wait_for(|signals| signals.ask.is_some()) => return Ok(self.asked_again()),
                }
                *allowed = Some(target);
            }
        }
        let parent = self.parent.as_ref().and_then(|parent| parent.connection()).and_then(|connection| connection.server());
        let opened = tokio::select! {
            opened = Connection::open(&self.request.endpoint, parent, &self.request.project, &*self.shared.trust) => opened,
            () = self.wait_for(|signals| signals.ask.is_some()) => return Ok(self.asked_again()),
        };
        let (connection, incoming) = opened?;
        let connection = Arc::new(connection);
        *lock(&self.connection) = Some(Arc::clone(&connection));
        let events = self.shared.runtime.spawn(Arc::clone(self).handle(Arc::clone(&connection), incoming));
        let result = tokio::select! {
            result = self.converse(&connection, configuration, again) => result,
            () = self.wait_for(|signals| signals.ask.is_some()) => Ok(()),
        };
        self.say_goodbye(&connection).await;
        lock(&self.connection).take();
        lock(&self.unsent).take();
        let (signals, last_words) = (self.signals.borrow().clone(), connection.last_words());
        drop(connection);
        // What the debugger wrote last still has to reach the console.
        let abort = events.abort_handle();
        if tokio::time::timeout(GOODBYE, events).await.is_err() {
            abort.abort();
        }
        self.shared.forget_bound(self.id);
        if signals.ask.is_some() {
            return Ok(self.asked_again());
        }
        result.map_err(|failure| match last_words.trim() {
            "" => failure,
            words => format!("{failure}\n{words}"),
        })?;
        Ok(signals.again)
    }

    fn asked_again(&self) -> Option<Value> {
        (self.signals.borrow().ask == Some(Ask::Restart)).then_some(Value::Null)
    }

    /// From the first word until the program has ended.
    async fn converse(
        self: &Arc<Self>,
        connection: &Current,
        mut configuration: Map<String, Value>,
        again: Option<Value>,
    ) -> Result<(), String> {
        let can = connection
            .request(
                "initialize",
                json!({
                    "clientID": "handshake",
                    "clientName": "Handshake",
                    "adapterID": self.request.adapter,
                    "pathFormat": "path",
                    "linesStartAt1": true,
                    "columnsStartAt1": true,
                    "supportsVariableType": true,
                    "supportsVariablePaging": true,
                    "supportsRunInTerminalRequest": self.shared.host.has_terminal(),
                    "supportsStartDebuggingRequest": true,
                    "supportsProgressReporting": true,
                    "supportsInvalidatedEvent": true,
                    "supportsMemoryReferences": true,
                    "supportsMemoryEvent": true,
                    "supportsANSIStyling": true,
                }),
            )
            .await?;
        let can = if can.is_null() { Default::default() } else { typed(Ok(can))? };
        self.update(|state| state.can = can);
        self.exceptions_offered();

        if self.request.without_debugging {
            configuration.insert("noDebug".to_owned(), true.into());
        }
        if let Some(again) = again.filter(|again| !again.is_null()) {
            configuration.insert("__restart".to_owned(), again);
        }
        let command = if self.request.attach { "attach" } else { "launch" };
        // Many debuggers answer only after the breakpoints were sent, and some before they want them.
        let start = connection.request_within(command, configuration.into(), START);
        tokio::pin!(start);
        let mut started = false;
        loop {
            tokio::select! {
                answer = &mut start, if !started => {
                    answer?;
                    started = true;
                }
                () = self.wait_for(|signals| signals.initialized || signals.closed || signals.terminated) => break,
            }
        }
        if !self.signals.borrow().initialized {
            return if started { self.end_of_debugger() } else { start.await.map(drop) };
        }
        if !self.request.without_debugging {
            // First open the gate and then ask for everything: a change in between is sent twice and not lost.
            *lock(&self.unsent) = Some(Changes::default());
            let everything = self.shared.breakpoints(|points| points.everything());
            self.breakpoints_changed(everything);
            self.send_breakpoints().await;
        }
        if self.read(|state| state.can.supports_configuration_done_request) {
            connection.request("configurationDone", json!({})).await?;
        }
        if !started {
            start.await?;
        }
        self.update(|state| state.phase = Phase::Active);
        self.wait_for(|signals| signals.terminated || signals.closed).await;
        self.end_of_debugger()
    }

    fn end_of_debugger(&self) -> Result<(), String> {
        if self.signals.borrow().terminated {
            return Ok(());
        }
        Err("the debugger ended unexpectedly".to_owned())
    }

    async fn say_goodbye(&self, connection: &Current) {
        self.update(|state| state.phase = Phase::Ending);
        let goodbye = async {
            let signals = self.signals.borrow().clone();
            let can = self.read(|state| state.can.clone());
            if signals.ask == Some(Ask::Stop) && !self.request.attach && can.supports_terminate_request && !signals.terminated {
                let _ = connection.request_within("terminate", json!({}), GOODBYE).await;
                let _ = tokio::time::timeout(GOODBYE, self.wait_for(|signals| signals.terminated || signals.closed)).await;
            }
            if !self.signals.borrow().closed {
                let mut arguments = json!({ "restart": signals.ask == Some(Ask::Restart) });
                if can.support_terminate_debuggee {
                    arguments["terminateDebuggee"] = (!self.request.attach).into();
                }
                // Whatever it answers, it is ended below.
                let _ = connection.request_within("disconnect", arguments, GOODBYE).await;
            }
            GOODBYE
        };
        let grace = tokio::select! {
            grace = goodbye => grace,
            () = self.wait_for(|signals| signals.ask == Some(Ask::Force)) => Duration::ZERO,
        };
        Arc::clone(connection).close(grace).await;
    }

    async fn wait_for(&self, condition: impl FnMut(&Signals) -> bool) {
        // The sender lives in `self`, so this cannot fail.
        let _ = self.signals.subscribe().wait_for(condition).await;
    }

    fn ask(&self, ask: Ask) {
        // A child on the server of its parent is a part of it.
        if let (Endpoint::ParentServer, Some(parent)) = (&self.request.endpoint, &self.parent) {
            parent.ask(ask);
        }
        self.signals.send_modify(|signals| {
            signals.ask = Some(if ask == Ask::Stop && signals.ask == Some(Ask::Stop) { Ask::Force } else { ask });
        });
    }

    /// Because another session ended. It keeps its time to say goodbye.
    pub(crate) fn stop_once(&self) {
        self.signals.send_modify(|signals| {
            signals.ask.get_or_insert(Ask::Stop);
        });
    }

    pub(crate) fn end_now(&self) {
        self.signals.send_modify(|signals| signals.ask = Some(Ask::Force));
    }

    pub(crate) fn connection(&self) -> Option<Current> {
        lock(&self.connection).clone()
    }

    /// Changes the state and tells the screen.
    pub(crate) fn update<R>(&self, change: impl FnOnce(&mut SessionState) -> R) -> R {
        let result = change(&mut lock(&self.state));
        self.shared.changed();
        result
    }

    fn write(&self, kind: EntryKind, text: &str, source: Option<(Source, usize)>, value: Option<NodeId>) {
        let covered = match kind {
            EntryKind::Error => self.request.hidden.cover(text),
            _ => text.into(),
        };
        self.update(|state| {
            for id in state.console.add(kind, &covered, source, value) {
                state.values.remove(&id);
            }
        });
    }

    /// A refusal of something the person asked for goes to the console.
    pub(crate) fn report(self: &Arc<Self>, answer: impl std::future::Future<Output = Result<Value, String>> + Send + 'static) {
        let session = Arc::clone(self);
        self.shared.runtime.spawn(async move {
            if let Err(error) = answer.await {
                session.write(EntryKind::Error, &error, None, None);
            }
        });
    }

    /// A command that lets the shown thread go on. `arguments` gets its id.
    pub(crate) fn control(self: &Arc<Self>, command: &'static str, arguments: impl FnOnce(i64) -> Value) {
        let Some(connection) = self.connection() else { return };
        let told = {
            let mut state = lock(&self.state);
            let stops = state.stops;
            let thread = state.stopped_thread().filter(|_| state.told.is_none_or(|(told, _)| told != stops));
            if thread.is_some() {
                state.told = Some((stops, command));
            }
            thread.map(|thread| (thread, stops))
        };
        let Some((thread, stops)) = told else { return };
        let answer = connection.request(command, arguments(thread));
        let session = Arc::clone(self);
        self.shared.runtime.spawn(async move {
            match answer.await {
                // When it has stopped again meanwhile, that is the truth.
                Ok(body) => session.update(|state| {
                    if state.stops == stops {
                        let all = body["allThreadsContinued"].as_bool() != Some(false);
                        state.runs((!all).then_some(thread));
                    }
                }),
                Err(error) => {
                    session.update(|state| {
                        if state.stops == stops {
                            state.told = None;
                        }
                    });
                    session.write(EntryKind::Error, &error, None, None);
                }
            }
        });
    }

    /// LLDB keeps a step that a breakpoint interrupted, and ends it at some later moment with a stop of its own. When the
    /// person has chosen to go on since, nobody waits for that stop.
    pub(crate) fn is_old_step(&self, reason: &str) -> bool {
        let is_lldb = LLDB_TYPES.contains(&self.request.adapter.as_str());
        is_lldb && reason == "step" && self.read(|state| state.told.is_some_and(|(_, command)| command == "continue"))
    }

    // Breakpoints.

    pub(crate) fn breakpoints_changed(&self, changes: Changes) {
        if let Some(unsent) = lock(&self.unsent).as_mut() {
            unsent.add(changes);
        }
    }

    /// Call it after the capabilities have the filters. Before the start of the program the debugger gets them with all
    /// other breakpoints.
    pub(crate) fn exceptions_offered(self: &Arc<Self>) {
        let can = self.read(|state| state.can.clone());
        self.shared.offer_exceptions(&self.request.adapter, &can);
        self.breakpoints_changed(Changes { exceptions: true, ..Changes::default() });
        let session = Arc::clone(self);
        self.shared.runtime.spawn(async move { session.send_breakpoints().await });
    }

    pub(crate) async fn send_breakpoints(&self) {
        let _one_at_a_time = self.sending.lock().await;
        let Some(connection) = self.connection() else { return };
        let changes = lock(&self.unsent).as_mut().map(std::mem::take).unwrap_or_default();
        if changes.is_empty() {
            return;
        }
        let can = self.read(|state| state.can.clone());
        for file in &changes.files {
            let (ids, points) = self.shared.with_breakpoints(|all| all.request_for_file(self.id, file, &can));
            let counts = points.iter().any(|point| point.get("hitCondition").is_some());
            let lines: Vec<_> = points.iter().map(|point| point["line"].clone()).collect();
            let arguments = json!({ "source": file_source(file), "breakpoints": points, "lines": lines });
            self.send_points(&connection, "setBreakpoints", ids, arguments).await;
            // Debuggers take all of a file as new ones after each change in it.
            if counts && self.read(|state| state.phase == Phase::Active) {
                let name = file.file_name().unwrap_or_default().to_string_lossy();
                self.write(EntryKind::Debugger, &format!("Breakpoints in {name} changed: hits are counted from zero again."), None, None);
            }
        }
        if (changes.functions || changes.exceptions) && can.supports_function_breakpoints {
            let (ids, points) = self.shared.breakpoints(|all| all.request_for_functions(&self.request.adapter, &can));
            self.send_points(&connection, "setFunctionBreakpoints", ids, json!({ "breakpoints": points })).await;
        }
        if changes.data && can.supports_data_breakpoints {
            let (ids, points) = self.shared.breakpoints(|all| all.request_for_data(self.id));
            self.send_points(&connection, "setDataBreakpoints", ids, json!({ "breakpoints": points })).await;
        }
        if changes.instructions && can.supports_instruction_breakpoints {
            let (ids, points) = self.shared.breakpoints(|all| all.request_for_instructions(self.id));
            self.send_points(&connection, "setInstructionBreakpoints", ids, json!({ "breakpoints": points })).await;
        }
        if changes.exceptions && !can.exception_breakpoint_filters.is_empty() {
            let arguments = self.shared.breakpoints(|all| all.request_for_exceptions(&self.request.adapter, &can));
            if let Err(error) = connection.request("setExceptionBreakpoints", arguments).await {
                self.write(EntryKind::Error, &error, None, None);
            }
        }
        self.shared.changed();
    }

    async fn send_points(&self, connection: &Current, command: &str, ids: Vec<u64>, arguments: Value) {
        let answer = typed::<WireBreakpoints>(connection.request(command, arguments).await);
        self.shared.with_breakpoints(|all| match answer {
            Ok(answer) => all.answered(self.id, &ids, answer.breakpoints),
            Err(error) => all.refused(self.id, &ids, &error),
        });
    }

    // What the program looks like at a stop.

    pub(crate) async fn load_stop(self: Arc<Self>, connection: Current, stops: u64, hits: Vec<i64>, keep_focus: bool, first: Option<i64>) {
        if let Ok(answer) = typed::<WireThreads>(connection.request("threads", Value::Null).await) {
            self.update(|state| {
                if state.stops == stops {
                    let stop = first.and_then(|id| state.thread(id)).and_then(|thread| thread.stop.clone());
                    state.name_threads(answer.threads.into_iter().map(|thread| (thread.id, thread.name)));
                    // A debugger that stops all threads may name new ones only now.
                    let all = state.threads.iter().filter(|thread| thread.stop.is_some()).count() > 1;
                    if let (Some(id), Some(stop)) = (first, stop) {
                        state.thread_mut(id).stop = Some(stop);
                    }
                    if all || first.is_none() {
                        state.threads.iter_mut().for_each(|thread| {
                            thread.stop.get_or_insert_with(Default::default);
                        });
                    }
                }
            });
        }
        let thread = first.or_else(|| self.read(|state| state.threads.first().map(|thread| thread.id)));
        let Some(thread) = thread else { return };
        self.load_frames(thread).await;
        let top = self.read(|state| {
            let frame = state.thread(thread)?.frames.first()?;
            Some((PathBuf::from(frame.source.as_ref()?.path.as_ref()?), frame.line?))
        });
        let at = top.as_ref().map(|(file, line)| (file.as_path(), *line));
        self.shared.change_breakpoints(|points| points.stopped(self.id, &hits, at));
        let (current, exception) = self.update(|state| {
            let current = state.stops == stops;
            if current && !(keep_focus && state.focus.is_some()) {
                let frames = state.thread(thread).map_or(&[][..], |thread| &thread.frames);
                let depth = frames.iter().position(|frame| frame.source.is_some() && !frame.subtle).unwrap_or(0);
                state.focus = Some(Focus { thread, depth });
                state.view += 1;
            }
            let exception = state.thread(thread).and_then(|thread| thread.stop.as_ref()).is_some_and(|stop| stop.reason == "exception");
            (current, exception && state.can.supports_exception_info_request)
        });
        if !current {
            return;
        }
        self.shared.session_stopped(self.id);
        if exception {
            let info = typed(connection.request("exceptionInfo", json!({ "threadId": thread })).await).ok();
            self.update(|state| {
                if state.stops == stops {
                    state.exception = info;
                }
            });
        }
        self.load_values().await;
        self.follow_disassembly().await;
    }

    async fn load_frames(&self, thread: i64) {
        let Some(connection) = self.connection() else { return };
        let (start, stops) = self.read(|state| (state.thread(thread).map_or(0, |thread| thread.frames.len()), state.stops));
        let arguments = json!({ "threadId": thread, "startFrame": start, "levels": FRAMES });
        let answer = typed::<WireStack>(connection.request("stackTrace", arguments).await);
        self.update(|state| {
            if state.stops != stops {
                return;
            }
            let thread = state.thread_mut(thread);
            // Someone else may have asked for the same part.
            if thread.frames.len() != start {
                return;
            }
            match answer {
                Ok(stack) => {
                    let fetched = stack.stack_frames.len();
                    thread.frames.extend(stack.stack_frames.into_iter().map(Frame::from));
                    let known = thread.frames.len();
                    thread.more_frames = fetched > 0
                        && stack.total_frames.map_or(fetched == FRAMES, |total| usize::try_from(total).is_ok_and(|total| total > known));
                    thread.failure = None;
                }
                Err(error) => thread.failure = Some(error),
            }
        });
    }

    /// Fetches the scopes and the watches of the shown frame.
    async fn load_values(self: &Arc<Self>) {
        let Some(connection) = self.connection() else { return };
        let (frame, view) = self.read(|state| {
            (state.focused_frame().map(|frame| (frame.id, frame.name.clone())), state.view)
        });
        let Some((frame, function)) = frame else { return };
        let answer = typed::<WireScopes>(connection.request("scopes", json!({ "frameId": frame })).await);
        let scopes = self.update(|state| {
            if state.view != view {
                return None;
            }
            state.values.clear(state.shown_function == function);
            state.shown_function = function;
            state.scopes = state.values.add_scopes(answer.map(|answer| answer.scopes).unwrap_or_default());
            Some(state.scopes.clone())
        });
        let Some(scopes) = scopes else { return };
        self.open_again(scopes);
        for watch in self.shared.watches() {
            self.load_watch(watch.id, &watch.expression).await;
        }
    }

    pub(crate) async fn load_watch(self: &Arc<Self>, id: u64, expression: &str) {
        if !self.read(SessionState::is_stopped) {
            return;
        }
        let view = self.read(|state| state.view);
        let value = self.evaluate(expression, "watch").await;
        let id = crate::watch_node(id);
        self.update(|state| {
            if state.view == view {
                let node = match value {
                    Ok(value) => with_name(value, expression),
                    Err(error) => Node::failed(expression.to_owned(), error),
                };
                state.values.insert(id.clone(), node);
            }
        });
        self.open_again(vec![id]);
    }

    pub(crate) fn forget_watch(&self, id: u64) {
        self.update(|state| state.values.remove(&crate::watch_node(id)));
    }

    async fn evaluate(&self, expression: &str, context: &str) -> Result<WireValue, String> {
        let connection = self.connection().ok_or("nothing is being debugged")?;
        let frame = self.read(|state| state.focused_frame().filter(|_| state.is_stopped()).map(|frame| frame.id));
        let arguments = json!({ "expression": expression, "context": context, "frameId": frame });
        typed(connection.request("evaluate", crate::breakpoints::without_nulls(arguments)).await)
    }

    /// Values may have changed although the program did not run.
    pub(crate) async fn show_again(self: &Arc<Self>) {
        let stopped = self.update(|state| {
            state.view += 1;
            state.memory_version += 1;
            state.is_stopped()
        });
        if stopped {
            self.load_values().await;
        }
    }

    pub(crate) fn invalidated(self: &Arc<Self>, connection: Current, areas: &[String]) {
        let all = areas.is_empty() || areas.iter().any(|area| matches!(area.as_str(), "all" | "stacks" | "threads"));
        let session = Arc::clone(self);
        self.shared.runtime.spawn(async move {
            if !all {
                return session.show_again().await;
            }
            let (stops, thread) = session.update(|state| {
                state.stops += 1;
                state.threads.iter_mut().for_each(|thread| thread.frames.clear());
                (state.stops, state.focus.map(|focus| focus.thread))
            });
            if session.read(SessionState::is_stopped) {
                session.load_stop(connection, stops, Vec::new(), false, thread).await;
            }
        });
    }

    async fn handle(self: Arc<Self>, connection: Current, mut incoming: tokio::sync::mpsc::Receiver<Incoming>) {
        // Dropped with the connection, so that its end can be seen.
        let connection = Arc::downgrade(&connection);
        while let Some(message) = incoming.recv().await {
            match (message, connection.upgrade()) {
                (Incoming::Event { name, body }, connection) => self.event(connection, &name, body),
                (Incoming::Request { seq, command, arguments }, Some(connection)) => {
                    self.requested(connection, seq, command, arguments);
                }
                (Incoming::Request { .. }, None) => {}
            }
        }
        self.signal_closed();
    }

    fn signal_closed(&self) {
        self.signals.send_modify(|signals| signals.closed = true);
    }

    pub(crate) fn signal_initialized(&self) {
        self.signals.send_modify(|signals| signals.initialized = true);
    }

    pub(crate) fn signal_terminated(&self, again: Option<Value>) {
        self.signals.send_modify(|signals| {
            signals.terminated = true;
            signals.again = again;
        });
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    pub(crate) fn change(&self, change: impl FnOnce(&mut SessionState)) {
        self.update(change);
    }

    pub(crate) fn output(&self, kind: EntryKind, text: &str, source: Option<(Source, usize)>, value: Option<WireValue>) {
        let id = value.map(|value| {
            self.update(|state| {
                let number = state.console.entries().next_back().map_or(0, |entry| entry.id) + 1;
                let id = format!("console/{number}");
                state.values.insert(id.clone(), Node::from_wire(value, 0));
                id
            })
        });
        self.write(kind, text, source, id);
    }
}

pub(crate) fn typed<T: DeserializeOwned>(answer: Result<Value, String>) -> Result<T, String> {
    serde_json::from_value(answer?).map_err(|error| format!("the debugger gave an unreadable answer: {error}"))
}

fn with_name(value: WireValue, expression: &str) -> Node {
    let mut node = Node::from_wire(value, 0);
    node.name = expression.to_owned();
    node.expression.get_or_insert_with(|| expression.to_owned());
    node
}

pub(crate) fn file_source(file: &Path) -> Value {
    json!({ "name": file.file_name().map(|name| name.to_string_lossy()), "path": file.to_string_lossy() })
}

/// For a debugger that does not evaluate for the mouse: a variable such as `point.x` among the values that are open.
fn find_variable(state: &SessionState, expression: &str) -> Option<NodeId> {
    state.scopes.iter().find_map(|scope| {
        expression.split('.').try_fold(scope.clone(), |parent, name| {
            let Children::Open(children) = &state.values.get(&parent)?.children else { return None };
            children.iter().find(|child| state.values.get(child).is_some_and(|node| node.name == name)).cloned()
        })
    })
}
