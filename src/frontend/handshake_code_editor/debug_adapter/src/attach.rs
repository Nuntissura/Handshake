//! Connecting to a program that runs already. That gives the debugger full power over it, so the program must belong to
//! this Windows account, and the person must say yes to exactly this one.

use handshake_code_editor_helper_process::RunningProcess;
use serde_json::{Map, Value};
use tokio::sync::oneshot;

use crate::{DebugHost, Endpoint, SessionId};

/// Shown to the person before a debugger connects to a running program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachQuestion {
    pub session: SessionId,
    /// The name of the launch configuration.
    pub name: String,
    /// Which program it is: show its id, its path and when it started.
    pub process: RunningProcess,
    /// The port on which the program waits for a debugger, when it was found by that.
    pub port: Option<u16>,
}

/// Dropping it means no.
#[derive(Debug)]
pub struct AttachAnswer(oneshot::Sender<()>);

impl AttachAnswer {
    /// Only after the person said yes to this question.
    pub fn allow(self) {
        // The session may have been stopped meanwhile.
        let _ = self.0.send(());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    process: RunningProcess,
    port: Option<u16>,
}

impl Target {
    /// Finds the program that a configuration means, and puts its id in place of its name.
    pub(crate) fn of(configuration: &mut Map<String, Value>, endpoint: &Endpoint) -> Result<Self, String> {
        let text = |name: &str| configuration.get(name).and_then(Value::as_str);
        for field in ["attachCommands", "processCreateCommands", "targetCreateCommands", "waitFor", "listen", "websocketAddress"] {
            let is_set = configuration.get(field).is_some_and(|value| !value.is_null() && *value != Value::Bool(false));
            if is_set {
                return Err(format!("with `{field}` Handshake cannot know which program this connects to, so it does not do it"));
            }
        }
        let target = if let Endpoint::Address(host, port) = endpoint {
            Self::on_port(host, *port)?
        } else if let Some(id) = ["pid", "processId"].iter().find_map(|name| configuration.get(*name)?.as_u64()).filter(|id| *id > 0) {
            let process = u32::try_from(id).ok().and_then(RunningProcess::find);
            let process = process.ok_or_else(|| format!("no program of this Windows account has the id {id}"))?;
            Self { process, port: None }
        } else if let Some(port) = configuration.get("port").and_then(Value::as_u64) {
            let port = u16::try_from(port).map_err(|_| format!("there is no port {port}"))?;
            Self::on_port(text("address").or(text("host")).unwrap_or("localhost"), port)?
        } else if let Some(program) = text("program") {
            let process = by_path(program)?;
            configuration.insert("pid".to_owned(), process.id.into());
            Self { process, port: None }
        } else {
            return Err("the launch configuration does not say which program to connect to".to_owned());
        };
        if target.process.id == std::process::id() {
            return Err("Handshake cannot debug itself: it would stand still together with the debugger".to_owned());
        }
        Ok(target)
    }

    fn on_port(host: &str, port: u16) -> Result<Self, String> {
        if !["localhost", "127.0.0.1", "::1", "[::1]"].contains(&host) {
            return Err(format!("{host} is another computer: Handshake only connects to programs of this one"));
        }
        let process = RunningProcess::listening_on(port);
        let process = process.ok_or_else(|| format!("no single program of this Windows account waits on port {port}"))?;
        Ok(Self { process, port: Some(port) })
    }

    /// Time passes until the person answers, and until a restart.
    pub(crate) fn is_still_there(&self) -> bool {
        match self.port {
            Some(port) => RunningProcess::listening_on(port).as_ref() == Some(&self.process),
            None => self.process.still_runs(),
        }
    }

    pub(crate) async fn is_allowed(&self, host: &dyn DebugHost, session: SessionId, name: &str) -> Result<(), String> {
        let (yes, answer) = oneshot::channel();
        let question = AttachQuestion { session, name: name.to_owned(), process: self.process.clone(), port: self.port };
        host.confirm_attach(question, AttachAnswer(yes));
        answer.await.map_err(|_| "not connected: nobody allowed it".to_owned())?;
        if self.is_still_there() { Ok(()) } else { Err("the program has ended meanwhile".to_owned()) }
    }
}

/// The one process that runs this program.
fn by_path(program: &str) -> Result<RunningProcess, String> {
    let all = RunningProcess::of_this_account();
    let wanted = std::path::Path::new(program);
    let mut found = all.into_iter().filter(|process| process.path.as_ref().is_some_and(|path| crate::same_file(path, wanted)));
    match (found.next(), found.next()) {
        (Some(process), None) => Ok(process),
        (None, _) => Err(format!("{program} does not run now in this Windows account")),
        (Some(_), Some(_)) => Err(format!("{program} runs more than once: choose one by its id, with `pid`")),
    }
}
