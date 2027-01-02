//! Starting the `git` program.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use handshake_program_environment::{command as program, Reader};

use crate::{Error, ErrorKind};

/// What the one who asks can see and stop of a running action.
#[derive(Clone, Default)]
pub struct Control {
    /// Set it to end a reading or network action. An action that is writing runs to its end.
    pub stop: Arc<AtomicBool>,
    /// Gets what Git says while it talks to a remote, for example `Receiving objects: 40%`.
    pub progress: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    /// Gets every command after it ended, for the Git output that a person can open.
    pub log: Option<Arc<dyn Fn(&LogLine) + Send + Sync>>,
    /// The person trusts the folder. Only then may Git start the programs that the repository names: hooks, filters,
    /// a file watcher, helpers for signing and for the network.
    pub trusted: bool,
    /// Filters to switch off, because the folder is not trusted.
    pub(crate) filters: Vec<String>,
}

/// One command, without sign-in details and without the text of messages.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LogLine {
    pub folder: PathBuf,
    pub command: String,
    pub millis: u64,
    pub worked: bool,
    pub said: String,
}

pub(crate) struct Output {
    status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    pub fn code(&self) -> Option<i32> {
        self.status.code()
    }

    pub fn worked(&self) -> bool {
        self.status.success()
    }

    /// Some refusals, such as "nothing to commit", are on the normal output.
    pub fn said(&self) -> String {
        let said = readable(&self.stderr);
        if said.is_empty() { readable(&self.stdout) } else { said }
    }

    pub fn failure(&self) -> Error {
        let said = self.said();
        Error::new(ErrorKind::Failed, if said.is_empty() { "Git stopped without saying why.".to_owned() } else { said })
    }
}

/// What Git said, without sign-in details, its advice for a command line, and percentages that it overwrote.
fn readable(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines = text.lines().filter_map(|line| line.trim_end().rsplit('\r').next());
    let lines: Vec<&str> = lines.filter(|line| !line.starts_with("hint:")).collect();
    without_sign_in(lines.join("\n").trim())
}

/// How one command runs.
#[derive(Clone, Copy, Default)]
pub(crate) struct How<'a> {
    pub input: Option<&'a [u8]>,
    /// It may be ended halfway.
    pub may_stop: bool,
    pub progress: bool,
    /// No window may ask for sign-in details.
    pub unattended: bool,
}

pub(crate) const READING: How<'static> = How { input: None, may_stop: true, progress: false, unattended: false };
pub(crate) const WRITING: How<'static> = How { input: None, may_stop: false, progress: false, unattended: false };

/// Commands that get paths here. A path is the name of one file, never a pattern. This is not set for the others:
/// `stash` cleans up with patterns of its own, and hooks would inherit it.
const WITH_PATHS: [&str; 9] = ["add", "blame", "checkout", "diff", "log", "ls-files", "ls-tree", "restore", "rm"];

/// Git and its sign-in programs reach the network and the person's keys with these. A person may have set them only for
/// the session in which Handshake was started.
const FOR_GIT: [&str; 13] = [
    "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY", "SSL_CERT_*", "GIT_SSL_*", "SSH_AUTH_SOCK", "SSH_AGENT_PID",
    "GIT_SSH", "GIT_SSH_COMMAND", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GCM_*",
];

pub(crate) fn run<S: AsRef<str>>(folder: &Path, control: &Control, how: How, args: &[S]) -> Result<Output, Error> {
    let stopped = || how.may_stop && control.stop.load(Ordering::Acquire);
    let halted = || Error::new(ErrorKind::Stopped, "The action was stopped.");
    if stopped() {
        return Err(halted());
    }
    let started = Instant::now();
    let no_start = |error: std::io::Error| Error::new(ErrorKind::NoGit, format!("Git cannot be started: {error}"));
    let mut command = program("git", Reader::Person, &FOR_GIT).map_err(no_start)?;
    command.args(["-c", "core.longpaths=true", "-c", "core.quotepath=false", "-c", "log.showSignature=false"]);
    if !control.trusted {
        start_nothing(&mut command, &control.filters);
    }
    if args.first().is_some_and(|first| WITH_PATHS.contains(&first.as_ref())) {
        command.arg("--literal-pathspecs");
    }
    if how.may_stop {
        // Reading must not leave a lock behind when it is ended.
        command.arg("--no-optional-locks");
    }
    command.arg("-C").arg(folder);
    for (place, word) in args.iter().map(AsRef::as_ref).enumerate() {
        command.arg(word);
        if place == 0 {
            command.args(quiet_options(word, control.trusted));
        }
        // `stash show` has its options after the second word.
        if place == 1 && word == "show" {
            command.args(quiet_options("show", control.trusted));
        }
    }
    // A server that was itself started by Git must not hand on that other repository.
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_PREFIX", "GIT_EXTERNAL_DIFF"] {
        command.env_remove(name);
    }
    // Nobody sits at a terminal, and prepared messages are taken as they are.
    // A few refusals are recognised by their English words.
    command.env("LANGUAGE", "en").env("GIT_TERMINAL_PROMPT", "0").env("GIT_EDITOR", ":").env("GIT_SEQUENCE_EDITOR", ":");
    if how.unattended {
        command.env("GCM_INTERACTIVE", "never").env("GIT_ASKPASS", "").env("SSH_ASKPASS_REQUIRE", "never");
        command.env_remove("SSH_ASKPASS");
    }
    command.stdin(if how.input.is_some() { Stdio::piped() } else { Stdio::null() });
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    no_window(&mut command);

    let mut child = command.spawn().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => Error::new(ErrorKind::NoGit, "Git is not installed, or the folder does not exist."),
        _ => no_start(error),
    })?;
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let progress = control.progress.as_deref().filter(|_| how.progress);
    let ended = std::thread::scope(|scope| {
        if let (Some(mut stdin), Some(input)) = (stdin, how.input) {
            // Git may end before it read everything; its own answer then says why.
            scope.spawn(move || drop(stdin.write_all(input)));
        }
        let stdout = scope.spawn(move || read_to_end(stdout, None));
        let stderr = scope.spawn(move || read_to_end(stderr, progress));
        let status = wait(&mut child, stopped);
        let bytes = |reader: std::thread::ScopedJoinHandle<'_, Vec<u8>>| reader.join().unwrap_or_default();
        (status, bytes(stdout), bytes(stderr))
    });
    let (status, stdout, stderr) = ended;
    let output = status
        .map_err(|error| Error::new(ErrorKind::Failed, format!("Git could not be followed: {error}")))?
        .map(|status| Output { status, stdout, stderr });
    if let Some(log) = &control.log {
        let words: Vec<String> = args.iter().map(|word| without_sign_in(word.as_ref())).collect();
        log(&LogLine {
            folder: folder.to_path_buf(),
            command: format!("git {}", words.join(" ")),
            millis: started.elapsed().as_millis() as u64,
            worked: output.as_ref().is_some_and(Output::worked),
            said: output.as_ref().map_or("stopped".to_owned(), |output| readable(&output.stderr)),
        });
    }
    output.ok_or_else(halted)
}

/// Options so that a comparison shows the lines themselves and not what another program makes of them.
fn quiet_options(command: &str, trusted: bool) -> &'static [&'static str] {
    match command {
        "blame" => &["--no-textconv"],
        "log" | "show" => &["--no-ext-diff", "--no-textconv"],
        // Git looks into a submodule with the settings of that submodule, which are not switched off here.
        "diff" if !trusted => &["--no-ext-diff", "--no-textconv", "--ignore-submodules=dirty"],
        "diff" => &["--no-ext-diff", "--no-textconv"],
        "status" if !trusted => &["--ignore-submodules=dirty"],
        _ => &[],
    }
}

/// Switch off every program that the settings of a repository can name and that reading would start.
fn start_nothing(command: &mut Command, filters: &[String]) {
    for setting in ["core.fsmonitor=false", "core.hooksPath=/dev/null", "core.sshCommand=false", "safe.bareRepository=explicit"] {
        command.args(["-c", setting]);
    }
    for filter in filters {
        for off in ["clean=", "smudge=", "process=", "required=false"] {
            command.args(["-c", &format!("filter.{filter}.{off}")]);
        }
    }
    // A repository can be incomplete and fetch what is missing while it is read.
    command.env("GIT_NO_LAZY_FETCH", "1");
}

/// `None` when it was ended because `stopped` became true.
fn wait(child: &mut Child, stopped: impl Fn() -> bool) -> std::io::Result<Option<ExitStatus>> {
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if stopped() {
            end_with_helpers(child);
            child.wait()?;
            return Ok(None);
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

/// Git does its network work in helper programs, and the `git` on the path is itself only a starter. Ending the
/// starter alone would leave them running.
fn end_with_helpers(child: &mut Child) {
    #[cfg(windows)]
    {
        let system = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| "C:\\Windows".into());
        if let Ok(mut command) = program(system.join("System32").join("taskkill.exe"), Reader::Model, &[]) {
            command.args(["/T", "/F", "/PID", &child.id().to_string()]);
            command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            no_window(&mut command);
            let _ = command.status();
        }
    }
    // Already ended when the lines above worked.
    let _ = child.kill();
}

/// Without this every command flashes a console window over the app.
fn no_window(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

fn read_to_end(pipe: Option<impl Read>, progress: Option<&(dyn Fn(&str) + Send + Sync)>) -> Vec<u8> {
    let Some(mut pipe) = pipe else { return Vec::new() };
    let mut all = Vec::new();
    let Some(progress) = progress else {
        let _ = pipe.read_to_end(&mut all);
        return all;
    };
    let mut part = [0u8; 4096];
    let mut line = Vec::new();
    while let Ok(read @ 1..) = pipe.read(&mut part) {
        for byte in &part[..read] {
            if matches!(byte, b'\r' | b'\n') {
                let text = String::from_utf8_lossy(&line);
                if !text.trim().is_empty() {
                    progress(&without_sign_in(text.trim()));
                }
                // A percentage that is overwritten is not kept.
                if *byte == b'\n' {
                    all.extend_from_slice(&line);
                    all.push(b'\n');
                }
                line.clear();
            } else {
                line.push(*byte);
            }
        }
    }
    all.extend_from_slice(&line);
    all
}

/// Take the user name, password and query out of every web address in a text. The user name of `ssh` stays: it is
/// the same for everybody.
pub fn without_sign_in(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        clean.push_str(before);
        let end = after
            .find(|letter: char| letter.is_whitespace() || matches!(letter, '\'' | '"' | '<' | '>' | '|'))
            .unwrap_or(after.len());
        let (address, next) = after.split_at(end);
        let host_end = address.find(['/', '?', '#']).unwrap_or(address.len());
        let (host, path) = address.split_at(host_end);
        // A password can hold an `@` or a `/` that was not written as %2F; the last `@` is the real one.
        let (host, path) = match path.rfind('@') {
            Some(at) if host.contains(':') && !host.contains('@') => (&path[at..], ""),
            _ => (host, path),
        };
        let ssh = before.to_ascii_lowercase().ends_with("ssh://");
        match host.rsplit_once('@') {
            Some((person, host)) => {
                if let Some(name) = person.split(':').next().filter(|name| ssh && !name.is_empty()) {
                    clean.push_str(name);
                    clean.push('@');
                }
                clean.push_str(host);
            }
            None => clean.push_str(host),
        }
        clean.push_str(path.split(['?', '#']).next().unwrap_or_default());
        rest = next;
    }
    clean.push_str(rest);
    clean
}
