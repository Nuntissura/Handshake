use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use handshake_code_editor_helper_process::{FolderTrust, Framing, Helper, Limits, Program, Stream};
use handshake_dependencies::{locate, Located, Places};
use tokio::sync::watch;

use crate::state::{Test, TestId, TestResult};

/// What a runner tells while it works.
pub(crate) enum Event {
    Output(String),
    Started(TestId),
    Ended(TestId, TestResult),
    /// A test that only a run could find.
    Found(Test),
}

/// What all runners need.
pub(crate) struct Context {
    pub project: PathBuf,
    pub places: Places,
    pub trust: Arc<dyn FolderTrust>,
    pub stop: watch::Receiver<bool>,
    pub tell: Box<dyn Fn(Event) + Send + Sync>,
}

impl Context {
    pub fn tool(&self, name: &str) -> Result<Located, String> {
        locate(name, &self.places).ok_or_else(|| format!("{name} was not found on this computer"))
    }

    /// A tool in the folder where it works, with the PATH it needs.
    pub fn program(&self, tool: &Located, folder: &Path) -> Program {
        let mut program = Program::for_project(&tool.file, &self.project).env("PATH", tool.path(&self.places));
        program.folder = folder.to_path_buf();
        program
    }

    pub fn output(&self, line: &str) {
        (self.tell)(Event::Output(line.to_owned()));
    }

    /// Runs a program to its end and hands over its lines. Returns the exit code.
    pub async fn run(&self, program: &Program, input: &[u8], mut line: impl FnMut(Stream, &str) + Send) -> Result<Option<i32>, String> {
        let limits = Limits { framing: Framing::Lines, live_stderr: true, ..Limits::default() };
        let (helper, mut messages) = Helper::start(program, &limits, &*self.trust).map_err(|error| error.to_string())?;
        if !input.is_empty() {
            // It may end without reading it; its exit code tells what that means.
            let _ = helper.send(input.to_vec());
        }
        let mut stop = self.stop.clone();
        loop {
            tokio::select! {
                message = messages.next_marked() => match message {
                    Some((stream, text)) => line(stream, String::from_utf8_lossy(&text).trim_end_matches('\r')),
                    None => break,
                },
                // The sender lives as long as the explorer. Without it nobody wants the result.
                _ = stop.wait_for(|stop| *stop) => {
                    helper.kill();
                    return Err("stopped".to_owned());
                }
            }
        }
        Ok(helper.ended().await.code)
    }

    /// The same for a program whose answer is its whole output. What it writes to stderr is shown, and is the reason when
    /// it fails.
    pub async fn ask(&self, program: &Program, input: &[u8]) -> Result<String, String> {
        let (mut answer, mut errors) = (String::new(), String::new());
        let code = self
            .run(program, input, |stream, line| {
                let text = if stream == Stream::Stdout { &mut answer } else { &mut errors };
                text.push_str(line);
                text.push('\n');
            })
            .await?;
        errors.lines().for_each(|line| self.output(line));
        if code == Some(0) {
            return Ok(answer);
        }
        let name = program.path.file_stem().unwrap_or_default().to_string_lossy();
        let why = if errors.trim().is_empty() { answer } else { errors };
        Err(format!("{name} failed: {}", last_lines(&why)))
    }
}

/// The end of a long text: that is where programs say what went wrong.
pub(crate) fn last_lines(text: &str) -> String {
    let lines: Vec<&str> = text.trim().lines().collect();
    lines[lines.len().saturating_sub(20)..].join("\n")
}

/// A PATH that starts with these folders.
pub(crate) fn path_with(folders: &[PathBuf], path: OsString) -> Result<OsString, String> {
    let all = folders.iter().cloned().chain(std::env::split_paths(&path));
    std::env::join_paths(all).map_err(|error| error.to_string())
}

/// `part` as it is written below `folder`, with `/`.
pub(crate) fn below(folder: &Path, part: &Path) -> String {
    part.strip_prefix(folder).unwrap_or(part).to_string_lossy().replace('\\', "/")
}
