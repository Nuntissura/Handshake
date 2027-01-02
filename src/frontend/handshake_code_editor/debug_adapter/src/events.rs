//! What a debugger says without being asked, and what it asks of the editor.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::breakpoints::from_wire;
use crate::connection::Connection;
use crate::host::{RunInTerminal, StartDebugging, TerminalAnswer};
use crate::protocol::{Module, WireBreakpoint, WireOutput, WireStopped, WireValue};
use crate::session::{typed, Session, StartRequest};
use crate::state::{EntryKind, Focus, Process, Progress, Stop};
use crate::Endpoint;

impl Session {
    /// Never waits: answers arrive on the same way as the events.
    pub(crate) fn event(self: &Arc<Self>, connection: Option<Arc<Connection>>, name: &str, body: Value) {
        let text = |name: &str| body[name].as_str().map(str::to_owned);
        match name {
            "initialized" => self.signal_initialized(),
            "terminated" => {
                let again = body["restart"].clone();
                let wanted = !again.is_null() && again != Value::Bool(false);
                self.signal_terminated(wanted.then_some(again));
            }
            "exited" => self.change(|state| state.exit_code = body["exitCode"].as_i64()),
            "stopped" => {
                if let (Some(connection), Ok(stopped)) = (connection, typed(Ok(body))) {
                    self.stopped(connection, stopped);
                }
            }
            "continued" => {
                let one = body["allThreadsContinued"].as_bool() == Some(false);
                self.change(|state| state.runs(body["threadId"].as_i64().filter(|_| one)));
            }
            "thread" => {
                let Some(id) = body["threadId"].as_i64() else { return };
                self.change(|state| match body["reason"].as_str() {
                    Some("exited") => state.threads.retain(|thread| thread.id != id),
                    _ => drop(state.thread_mut(id)),
                });
            }
            "output" => {
                if let Ok(output) = typed(Ok(body)) {
                    self.wrote(output);
                }
            }
            "breakpoint" => {
                let reason = text("reason").unwrap_or_default();
                if let Ok(point) = typed::<WireBreakpoint>(Ok(body["breakpoint"].clone())) {
                    self.shared().with_breakpoints(|all| all.adapter_changed(self.id(), &reason, point));
                }
            }
            "process" => {
                let process = Process { name: text("name").unwrap_or_default(), id: body["systemProcessId"].as_i64() };
                self.change(|state| state.process = Some(process));
            }
            "loadedSource" => {
                let Ok(source) = typed::<crate::Source>(Ok(body["source"].clone())) else { return };
                self.change(|state| {
                    let same = |known: &crate::Source| {
                        (&known.path, known.source_reference) == (&source.path, source.source_reference)
                    };
                    state.sources.retain(|known| !same(known));
                    if body["reason"] != "removed" {
                        state.sources.push(source);
                    }
                });
            }
            "module" => {
                let Ok(module) = typed::<Module>(Ok(body["module"].clone())) else { return };
                self.change(|state| match body["reason"].as_str() {
                    Some("removed") => state.modules.retain(|known| known.id != module.id),
                    _ => state.add_module(module),
                });
            }
            "memory" => self.change(|state| state.memory_version += 1),
            "capabilities" => {
                // Only what changed is sent, so it is laid over what was known.
                let Some(changes) = body["capabilities"].as_object() else { return };
                let on = |name: &str, known: &mut bool| {
                    if let Some(value) = changes.get(name).and_then(Value::as_bool) {
                        *known = value;
                    }
                };
                self.change(|state| {
                    let can = &mut state.can;
                    on("supportsRestartRequest", &mut can.supports_restart_request);
                    on("supportsRestartFrame", &mut can.supports_restart_frame);
                    on("supportsStepBack", &mut can.supports_step_back);
                    on("supportsConditionalBreakpoints", &mut can.supports_conditional_breakpoints);
                    on("supportsHitConditionalBreakpoints", &mut can.supports_hit_conditional_breakpoints);
                    on("supportsFunctionBreakpoints", &mut can.supports_function_breakpoints);
                    on("supportsDataBreakpoints", &mut can.supports_data_breakpoints);
                    on("supportsLogPoints", &mut can.supports_log_points);
                    on("supportsSetVariable", &mut can.supports_set_variable);
                    on("supportsCompletionsRequest", &mut can.supports_completions_request);
                    on("supportsTerminateRequest", &mut can.supports_terminate_request);
                    on("supportsGotoTargetsRequest", &mut can.supports_goto_targets_request);
                    on("supportsStepInTargetsRequest", &mut can.supports_step_in_targets_request);
                    on("supportsSteppingGranularity", &mut can.supports_stepping_granularity);
                    on("supportsModulesRequest", &mut can.supports_modules_request);
                    on("supportsReadMemoryRequest", &mut can.supports_read_memory_request);
                    on("supportsWriteMemoryRequest", &mut can.supports_write_memory_request);
                    on("supportsDisassembleRequest", &mut can.supports_disassemble_request);
                    on("supportsInstructionBreakpoints", &mut can.supports_instruction_breakpoints);
                });
                // CodeLLDB tells the filters of a language only when it knows that language.
                let filters = changes.get("exceptionBreakpointFilters").cloned().map(serde_json::from_value);
                if let Some(Ok(filters)) = filters {
                    self.change(|state| state.can.exception_breakpoint_filters = filters);
                    self.exceptions_offered();
                }
            }
            "invalidated" => {
                let areas = body["areas"].as_array().into_iter().flatten();
                let areas: Vec<_> = areas.filter_map(Value::as_str).map(str::to_owned).collect();
                if let Some(connection) = connection {
                    self.invalidated(connection, &areas);
                }
            }
            "progressStart" | "progressUpdate" => {
                let Some(id) = text("progressId") else { return };
                let text = |name: &str| text(name).map(|text| self.request().hidden.cover(&text).into_owned());
                self.change(|state| {
                    let progress: &mut Progress = state.progress.entry(id).or_default();
                    progress.title = text("title").unwrap_or(std::mem::take(&mut progress.title));
                    progress.message = text("message").or(progress.message.take());
                    progress.percent = body["percentage"].as_f64().or(progress.percent);
                });
            }
            "progressEnd" => {
                if let Some(id) = text("progressId") {
                    self.change(|state| drop(state.progress.remove(&id)));
                }
            }
            _ => {}
        }
    }

    fn stopped(self: &Arc<Self>, connection: Arc<Connection>, stopped: WireStopped) {
        let thread = stopped.thread_id;
        let goes_on = self.is_old_step(&stopped.reason);
        let mut stops = 0;
        self.change(|state| {
            state.stops += 1;
            state.memory_version += 1;
            stops = state.stops;
            state.told = None;
            let stop = Stop { reason: stopped.reason, description: stopped.description, text: stopped.text };
            if let Some(id) = thread {
                state.thread_mut(id);
            }
            // From now on a step is for this thread, also before its frames are known.
            if let Some(thread) = thread.filter(|_| !(stopped.preserve_focus_hint && state.focus.is_some())) {
                state.focus = Some(Focus { thread, depth: 0 });
            }
            let all = stopped.all_threads_stopped || thread.is_none();
            for known in &mut state.threads {
                if thread == Some(known.id) {
                    known.stop = Some(stop.clone());
                } else if all {
                    known.stop.get_or_insert_with(Stop::default);
                } else {
                    continue;
                }
                known.frames.clear();
                known.more_frames = true;
            }
        });
        if goes_on {
            return self.resume();
        }
        let loading = Arc::clone(self).load_stop(connection, stops, stopped.hit_breakpoint_ids, stopped.preserve_focus_hint, thread);
        self.shared().runtime.spawn(loading);
    }

    fn wrote(&self, mut output: WireOutput) {
        let kind = match output.category.as_deref() {
            Some("stdout") => EntryKind::Stdout,
            Some("stderr") => EntryKind::Stderr,
            Some("important") => EntryKind::Important,
            // Counts for the makers of the debugger.
            Some("telemetry") => return,
            _ => EntryKind::Debugger,
        };
        // A debugger tells which command line it starts. What the program itself writes stays as it is.
        if !matches!(kind, EntryKind::Stdout | EntryKind::Stderr) {
            output.output = self.request().hidden.cover(&output.output).into_owned();
        }
        if output.group.as_deref() == Some("end") {
            self.change(|state| state.console.group(false));
        }
        let source = output.source.zip(output.line.and_then(from_wire));
        let value = (output.variables_reference > 0).then(|| WireValue {
            value: output.output.trim_end().to_owned(),
            variables_reference: output.variables_reference,
            ..WireValue::default()
        });
        if !output.output.is_empty() {
            self.output(kind, &output.output, source, value);
        }
        if matches!(output.group.as_deref(), Some("start" | "startCollapsed")) {
            self.change(|state| state.console.group(true));
        }
    }

    pub(crate) fn requested(self: &Arc<Self>, connection: Arc<Connection>, seq: i64, command: String, arguments: Value) {
        match command.as_str() {
            "runInTerminal" => {
                let request = self.terminal_request(&arguments);
                let (answer, answered) = oneshot::channel();
                match request {
                    Ok(request) => self.shared().host.run_in_terminal(request, TerminalAnswer(answer)),
                    Err(error) => TerminalAnswer(answer).failed(error),
                }
                self.shared().runtime.spawn(async move {
                    let result = answered.await.unwrap_or_else(|_| Err("there is no terminal".to_owned()));
                    let body = result.map(|process| process.map_or(json!({}), |process| json!({ "processId": process })));
                    connection.respond(seq, &command, body);
                });
            }
            "startDebugging" => {
                let result = self.start_child(&connection, &arguments);
                connection.respond(seq, &command, result.map(|()| json!({})));
            }
            _ => connection.respond(seq, &command, Err(format!("{command} is not known here"))),
        }
    }

    fn terminal_request(&self, arguments: &Value) -> Result<RunInTerminal, String> {
        let project = self.request().project.clone();
        // The person may have taken the trust back since the session began.
        if !self.shared().trust.is_trusted(&project) {
            return Err(format!("the folder {} is not trusted", project.display()));
        }
        let command: Vec<String> = arguments["args"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|argument| argument.as_str().map(str::to_owned))
            .collect();
        if command.is_empty() {
            return Err("there is no program to start".to_owned());
        }
        let env = arguments["env"].as_object().into_iter().flatten();
        let folder = arguments["cwd"].as_str().filter(|folder| !folder.is_empty());
        Ok(RunInTerminal {
            session: self.id(),
            external: arguments["kind"] == "external",
            title: arguments["title"].as_str().map(str::to_owned),
            folder: folder.map_or_else(|| project.clone(), PathBuf::from),
            command,
            env: env.map(|(name, value)| (name.clone(), value.as_str().map(str::to_owned))).collect(),
            project,
        })
    }

    fn start_child(self: &Arc<Self>, connection: &Connection, arguments: &Value) -> Result<(), String> {
        let configuration = arguments["configuration"].as_object().cloned().ok_or("there is no configuration")?;
        let address = configuration.get("connect").and_then(|connect| {
            let port = u16::try_from(connect["port"].as_u64()?).ok()?;
            Some(Endpoint::Address(connect["host"].as_str().unwrap_or("127.0.0.1").to_owned(), port))
        });
        let request = StartDebugging {
            parent: self.id(),
            project: self.request().project.clone(),
            attach: arguments["request"] == "attach",
            proposal: address.or(connection.server().map(|_| Endpoint::ParentServer)),
            configuration,
        };
        let endpoint = self.shared().host.start_debugging(&request)?;
        let text = |name: &str| request.configuration.get(name).and_then(Value::as_str).map(str::to_owned);
        let start = StartRequest {
            name: text("name").map_or_else(|| self.request().name.clone(), |name| self.request().hidden.cover(&name).into_owned()),
            adapter: text("type").unwrap_or_else(|| self.request().adapter.clone()),
            attach: request.attach,
            endpoint,
            project: request.project,
            without_debugging: self.request().without_debugging,
            end_with: None,
            configuration: request.configuration,
            hidden: self.request().hidden.clone(),
        };
        self.shared().start(start, Some(Arc::clone(self)));
        Ok(())
    }
}
