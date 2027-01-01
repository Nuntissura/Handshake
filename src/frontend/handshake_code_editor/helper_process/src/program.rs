use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, Command};

use crate::tree::Tree;
use crate::{FolderTrust, Framing};

/// A program to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    /// Absolute path of the program.
    pub path: PathBuf,
    pub args: Vec<OsString>,
    /// Added to the environment of Handshake; `None` takes a variable away.
    pub env: Vec<(OsString, Option<OsString>)>,
    /// The folder it runs in.
    pub folder: PathBuf,
    project: Option<PathBuf>,
    unquoted: Option<OsString>,
}

impl Program {
    /// A program that works for a project. It starts only when the person trusts `project`.
    pub fn for_project(path: impl Into<PathBuf>, project: impl Into<PathBuf>) -> Self {
        let project = project.into();
        Self {
            path: path.into(),
            args: Vec::new(),
            env: Vec::new(),
            folder: project.clone(),
            project: Some(project),
            unquoted: None,
        }
    }

    /// A program that reads nothing of any project, such as a question for its version. It runs in its own folder.
    pub fn without_project(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self {
            folder: path.parent().map(Path::to_path_buf).unwrap_or_default(),
            path,
            args: Vec::new(),
            env: Vec::new(),
            project: None,
            unquoted: None,
        }
    }

    /// The folder whose trust is needed. A command line always needs it, for the folder it runs in.
    pub fn project(&self) -> Option<&Path> {
        self.project.as_deref().or(self.unquoted.as_ref().map(|_| self.folder.as_path()))
    }

    pub fn args<A: Into<OsString>>(mut self, args: impl IntoIterator<Item = A>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Text that follows the arguments exactly as it is, for `cmd /d /s /c "<command line>"`: `cmd` has other rules for
    /// quotes than other programs. Whoever writes this text decides what runs. Use it only for a command line that comes
    /// from a task of a trusted folder or from the person, never with a file name or other outside text put into it. For
    /// everything else there is [`args`](Self::args), which quotes.
    #[cfg(windows)]
    pub fn unquoted(mut self, text: impl Into<OsString>) -> Self {
        self.unquoted = Some(text.into());
        self
    }

    pub fn env(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((name.into(), Some(value.into())));
        self
    }

    /// Starts it with three pipes, without a window, as the root of a process tree of its own.
    pub(crate) fn spawn(&self, memory: Option<usize>, trust: &dyn FolderTrust) -> Result<(Child, Tree), StartError> {
        for path in [Some(self.path.as_path()), Some(&self.folder), self.project()].into_iter().flatten() {
            if !path.is_absolute() {
                return Err(StartError::NotAbsolute(path.to_path_buf()));
            }
        }
        if let Some(project) = self.project() {
            // Takes `..` out, so that the question is about the folder that is really meant.
            let project = std::path::absolute(project).map_err(StartError::Io)?;
            if !trust.is_trusted(&project) {
                return Err(StartError::NotTrusted(project));
            }
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(StartError::NoRuntime);
        }
        // With the separators of the system: `cmd` takes `System32/cmd.exe` in its own command line for its option `/c`.
        let path: PathBuf = self.path.components().collect();
        let mut command = Command::new(path);
        command
            .args(&self.args)
            .current_dir(&self.folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        if let Some(text) = &self.unquoted {
            command.raw_arg(text);
        }
        for (name, value) in &self.env {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        Tree::spawn(&mut command, memory)
    }
}

#[derive(Debug, Clone)]
pub struct Limits {
    pub framing: Framing,
    /// The largest message the program may send.
    pub message_bytes: usize,
    /// How much may wait for a program that reads slowly.
    pub waiting_bytes: usize,
    /// How long the program may take to read one message. After that it counts as stuck and is ended.
    pub write: Duration,
    /// How much of the end of its stderr is kept.
    pub stderr_bytes: usize,
    /// Also deliver its stderr through [`Messages`](crate::Messages), line by line, whatever the framing of its output.
    /// For programs that report there, such as cargo. The lines of both streams come in the order of arrival: two
    /// streams have no exact common order.
    pub live_stderr: bool,
    /// The most memory the program and everything it starts may use together. Windows only.
    pub memory: Option<usize>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            framing: Framing::ContentLength,
            message_bytes: 64 * 1024 * 1024,
            waiting_bytes: 64 * 1024 * 1024,
            write: Duration::from_secs(30),
            stderr_bytes: 64 * 1024,
            live_stderr: false,
            memory: None,
        }
    }
}

#[derive(Debug)]
pub enum StartError {
    /// The person has not trusted this project folder.
    NotTrusted(PathBuf),
    NotAbsolute(PathBuf),
    /// A program of the Microsoft Store: what it starts would go on after it. None of its code has run.
    FromStore(PathBuf),
    /// It crashed a moment ago; try again after this time.
    Waiting(Duration),
    /// It crashed too often. `stderr` is the end of what it wrote the last time.
    TooManyCrashes { stderr: String },
    /// Not called on a tokio runtime.
    NoRuntime,
    Io(std::io::Error),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotTrusted(folder) => write!(f, "the folder {} is not trusted", folder.display()),
            Self::NotAbsolute(path) => write!(f, "{} is not an absolute path", path.display()),
            Self::FromStore(path) => write!(
                f,
                "{} comes from the Microsoft Store, and what it starts could not be stopped; install it from its maker",
                path.display()
            ),
            Self::Waiting(time) => write!(f, "it crashed; the next start is in {} ms", time.as_millis()),
            Self::TooManyCrashes { stderr } if stderr.trim().is_empty() => write!(f, "it crashed too often"),
            Self::TooManyCrashes { stderr } => write!(f, "it crashed too often: {}", stderr.trim()),
            Self::NoRuntime => write!(f, "there is no runtime to start it on"),
            Self::Io(error) => write!(f, "it did not start: {error}"),
        }
    }
}

impl std::error::Error for StartError {}
