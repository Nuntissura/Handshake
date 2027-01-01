//! The commands a shell has run, as the shell itself marks them in its output.
//!
//! The marks are those of VS Code (633) and FinalTerm (133): prompt, typed line, output, end and folder. A shell that
//! reports only its command lines also works; then there is no exit code. Kept in memory only.

use std::collections::VecDeque;

use base64::Engine as _;

use crate::Place;

/// Commands kept, also after their lines have left the scrollback.
const KEPT: usize = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// At the prompt.
    Typing,
    Running,
    Done,
}

#[derive(Clone, Debug)]
pub struct Command {
    pub id: u64,
    pub progress: Progress,
    /// The line as it was entered.
    pub text: Option<String>,
    /// The folder it was entered in.
    pub folder: Option<String>,
    /// Not every shell tells it.
    pub exit: Option<i32>,
    /// Where things are, as long as they are in the scrollback.
    pub prompt: Option<Place>,
    pub input: Option<Place>,
    pub output: Option<Place>,
    pub end: Option<Place>,
}

impl Command {
    /// The line to mark and to jump to.
    pub fn line(&self) -> Option<u64> {
        self.input.or(self.prompt).map(|place| place.line)
    }

    pub fn failed(&self) -> bool {
        self.exit.is_some_and(|code| code != 0)
    }

    fn places(&mut self) -> [&mut Option<Place>; 4] {
        [&mut self.prompt, &mut self.input, &mut self.output, &mut self.end]
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Mark {
    Prompt,
    Input,
    Output,
    Finished(Option<i32>),
    Line(String),
    Folder(String),
}

impl Mark {
    /// `code` is the number of the operating system command, `rest` what follows it.
    pub fn read(code: &str, rest: &str) -> Option<Self> {
        match code {
            "133" | "633" => {
                let (kind, value) = rest.split_once(';').unwrap_or((rest, ""));
                Some(match kind {
                    "A" => Self::Prompt,
                    "B" => Self::Input,
                    "C" => Self::Output,
                    "D" => Self::Finished(value.split(';').next().and_then(|code| code.trim().parse().ok())),
                    "E" => Self::Line(line(value.split(';').next().unwrap_or_default())),
                    "P" => Self::Folder(unescape(value.strip_prefix("Cwd=")?)),
                    _ => return None,
                })
            }
            "7" => {
                let path = rest.strip_prefix("file://")?;
                let path = &path[path.find('/')?..];
                // `/C:/folder` names a drive.
                let drive = path.as_bytes().get(2) == Some(&b':');
                Some(Self::Folder(percent_decode(if drive { &path[1..] } else { path })))
            }
            "9" => Some(Self::Folder(rest.strip_prefix("9;")?.trim_matches('"').to_owned())),
            "1337" => Some(Self::Folder(rest.strip_prefix("CurrentDir=")?.to_owned())),
            _ => None,
        }
    }
}

/// Handshake's own shells report the line in base64; the scripts of VS Code write it out with escapes.
fn line(value: &str) -> String {
    base64::engine::general_purpose::STANDARD
        .decode(value)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .filter(|text| !text.chars().any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t')))
        .unwrap_or_else(|| unescape(value))
}

/// `\\` is a backslash and `\x3b` the character with that number.
fn unescape(value: &str) -> String {
    let mut out = Vec::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let number = (bytes[at..].starts_with(b"\\x"))
            .then(|| value.get(at + 2..at + 4).and_then(|hex| u8::from_str_radix(hex, 16).ok()))
            .flatten();
        if let Some(byte) = number {
            out.push(byte);
            at += 4;
        } else if bytes[at..].starts_with(b"\\\\") {
            out.push(b'\\');
            at += 2;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_decode(value: &str) -> String {
    let mut out = Vec::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let number = (bytes[at] == b'%')
            .then(|| value.get(at + 1..at + 3).and_then(|hex| u8::from_str_radix(hex, 16).ok()))
            .flatten();
        out.push(number.unwrap_or(bytes[at]));
        at += if number.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Default)]
pub struct Commands {
    all: VecDeque<Command>,
    next_id: u64,
    folder: Option<String>,
    /// This shell marks the start of output, so a line without that mark was not run.
    marks_output: bool,
    /// Where the shell last reported a line. Set also tells that it reports lines at all.
    reported: Option<Place>,
}

impl Commands {
    pub fn all(&self) -> &VecDeque<Command> {
        &self.all
    }

    /// The folder the shell is in.
    pub fn folder(&self) -> Option<&str> {
        self.folder.as_deref()
    }

    /// The command at the prompt or running.
    pub fn current(&self) -> Option<&Command> {
        self.all.back().filter(|command| command.progress != Progress::Done)
    }

    pub fn set_folder(&mut self, folder: String) {
        if let Some(command) = self.all.back_mut().filter(|command| command.progress == Progress::Typing) {
            command.folder = Some(folder.clone());
        }
        self.folder = Some(folder);
    }

    /// `typed` reads from the screen what stands from one place up to another.
    pub fn mark(&mut self, mark: Mark, at: Place, typed: impl Fn(Place, Place) -> String) {
        match mark {
            Mark::Folder(folder) => self.set_folder(folder),
            Mark::Prompt => {
                self.finish(None, at, &typed);
                // What stood here before is written over.
                for place in self.all.iter_mut().flat_map(Command::places) {
                    if place.is_some_and(|place| place.line >= at.line && place > at) {
                        *place = None;
                    }
                }
                self.begin(Progress::Typing).prompt = Some(at);
            }
            Mark::Input => {
                if let Some(command) = self.typing() {
                    command.input = Some(at);
                }
            }
            Mark::Output => {
                self.marks_output = true;
                if let Some(command) = self.typing() {
                    command.output = Some(at);
                    command.progress = Progress::Running;
                }
            }
            Mark::Line(text) => {
                // Windows PowerShell reports the whole saved history when it reads it for the first line. Those lines
                // come while nothing is typed, or one after another at the same place; the entered one comes last.
                let again = self.reported.replace(at) == Some(at);
                let open = self.all.back_mut().filter(|command| command.progress != Progress::Done);
                let at_prompt = |command: &Command| command.progress == Progress::Typing && command.input.is_some();
                match open {
                    Some(command) if at_prompt(command) && command.input == Some(at) => {}
                    Some(command) if again || at_prompt(command) || command.text.is_none() => {
                        command.text = Some(text);
                    }
                    _ => {
                        self.finish(None, at, &typed);
                        let command = self.begin(Progress::Running);
                        command.prompt = Some(Place { line: at.line, column: 0 });
                        command.text = Some(text);
                    }
                }
            }
            Mark::Finished(exit) => self.finish(exit, at, &typed),
        }
    }

    fn typing(&mut self) -> Option<&mut Command> {
        self.all.back_mut().filter(|command| command.progress == Progress::Typing)
    }

    fn begin(&mut self, progress: Progress) -> &mut Command {
        self.next_id += 1;
        if self.all.len() >= KEPT {
            self.all.pop_front();
        }
        self.all.push_back(Command {
            id: self.next_id,
            progress,
            text: None,
            folder: self.folder.clone(),
            exit: None,
            prompt: None,
            input: None,
            output: None,
            end: None,
        });
        let last = self.all.len() - 1;
        &mut self.all[last]
    }

    fn finish(&mut self, exit: Option<i32>, at: Place, typed: &impl Fn(Place, Place) -> String) {
        let (marks_output, reports) = (self.marks_output, self.reported.is_some());
        let Some(command) = self.all.back_mut().filter(|command| command.progress != Progress::Done) else {
            return;
        };
        // A shell that does not report the line leaves it on the screen, behind the prompt.
        let ran = command.progress == Progress::Running || !marks_output;
        if let (None, true, Some(input)) = (&command.text, ran, command.input.filter(|input| input.line < at.line)) {
            let end = command.output.unwrap_or(Place { line: input.line, column: usize::MAX });
            let text = typed(input, end);
            // With a space in front, a line is meant to stay out of the history.
            let hidden = reports && text.starts_with(' ');
            command.text = Some(text.trim().to_owned()).filter(|text| !text.is_empty() && !hidden);
        }
        // Nothing was entered, or the line was given up.
        if command.text.is_none() || (command.progress == Progress::Typing && marks_output) {
            self.all.pop_back();
            return;
        }
        command.progress = Progress::Done;
        command.exit = exit;
        command.end = Some(at);
    }

    pub fn places(&mut self) -> impl Iterator<Item = &mut Option<Place>> {
        self.all.iter_mut().flat_map(Command::places)
    }

    /// The lines before `first` are gone.
    pub fn forget_before(&mut self, first: u64) {
        for place in self.places() {
            if place.is_some_and(|place| place.line < first) {
                *place = None;
            }
        }
    }
}
