use std::path::{Path, PathBuf};

use handshake_code_editor_helper_process::Program;
use handshake_dependencies::{locate, Located, Places};
use serde::Deserialize;

/// The shell that runs the command lines of tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shell {
    /// Absolute path.
    pub path: PathBuf,
    /// Instead of the usual ones, such as `-Command`.
    pub args: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Cmd,
    PowerShell,
    Posix,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quoting {
    /// A sign in front of each special character.
    Escape,
    /// Nothing in it has a meaning for the shell.
    #[default]
    Strong,
    /// Variables of the shell still work in it.
    Weak,
}

/// An argument, or the name of a program, on a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    pub text: String,
    /// `None`: quoted only when it must be.
    pub quoting: Option<Quoting>,
}

impl Shell {
    pub fn new(path: PathBuf) -> Self {
        Self { path, args: None }
    }

    /// PowerShell on Windows, as in VS Code; elsewhere the shell of the person.
    pub fn of_this_system(project: &Path) -> Option<Self> {
        let places = places(project);
        let find = |name: &str| find_program(name, &places).map(|found| found.file);
        if cfg!(windows) {
            return ["pwsh", "powershell", "cmd"].into_iter().find_map(find).map(Self::new);
        }
        let own = std::env::var_os("SHELL").map(PathBuf::from).filter(|path| path.is_absolute() && path.is_file());
        own.or_else(|| find("sh")).map(Self::new)
    }

    fn kind(&self) -> Kind {
        match self.path.file_stem().map(|name| name.to_string_lossy().to_lowercase()).as_deref() {
            Some("cmd") => Kind::Cmd,
            Some("pwsh" | "powershell") => Kind::PowerShell,
            _ => Kind::Posix,
        }
    }

    /// One command line. A command without arguments is taken as the line itself, as in VS Code.
    pub fn line(&self, command: &Word, args: &[Word]) -> String {
        let kind = self.kind();
        if args.is_empty() && command.quoting.is_none() {
            return command.text.clone();
        }
        let first = quote(kind, command);
        // PowerShell takes a quoted text for a text and not for a program.
        let call = if kind == Kind::PowerShell && first != command.text { "& " } else { "" };
        let words = args.iter().map(|word| quote(kind, word));
        std::iter::once(format!("{call}{first}")).chain(words).collect::<Vec<_>>().join(" ")
    }

    /// The program that runs this line. The line is of a task of the project, so the project must be trusted.
    pub(crate) fn program(&self, line: &str, project: &Path) -> Program {
        let program = Program::for_project(&self.path, project);
        if let Some(args) = &self.args {
            return program.args(args).args([line]);
        }
        match self.kind() {
            #[cfg(windows)]
            Kind::Cmd => program.args(["/d", "/s", "/c"]).unquoted(format!("\"{line}\"")),
            #[cfg(not(windows))]
            Kind::Cmd => program.args(["/d", "/s", "/c", line]),
            // Without this its answer is always 0 or 1, whatever the program said.
            Kind::PowerShell => program.args(["-NoLogo", "-Command", &format!("{line}\nexit $LASTEXITCODE")]),
            Kind::Posix => program.args(["-c", line]),
        }
    }
}

fn quote(kind: Kind, word: &Word) -> String {
    let text = &word.text;
    let special = match kind {
        Kind::Cmd => " \t&|<>^()\"",
        Kind::PowerShell => " \t\"'(){};|&<>,`@#$",
        Kind::Posix => " \t\"'(){};|&<>`\\$*?[]#~!",
    };
    let already = |mark: char| text.len() > 1 && text.starts_with(mark) && text.ends_with(mark);
    let quoting = match word.quoting {
        Some(quoting) => quoting,
        None if already('"') || already('\'') || (!text.is_empty() && !text.contains([' ', '\t'])) => return text.clone(),
        None => Quoting::Strong,
    };
    match (kind, quoting) {
        // Inside double quotes a program of Windows reads `\"` as a quote, and `\` before the end as part of it.
        (Kind::Cmd, _) => {
            let text = text.replace('"', "\\\"");
            let end = text.len() - text.trim_end_matches('\\').len();
            format!("\"{text}{}\"", "\\".repeat(end))
        }
        (_, Quoting::Escape) => {
            let sign = if kind == Kind::PowerShell { '`' } else { '\\' };
            let mut escaped = String::new();
            for character in text.chars() {
                if special.contains(character) {
                    escaped.push(sign);
                }
                escaped.push(character);
            }
            escaped
        }
        (Kind::PowerShell, Quoting::Strong) => format!("'{}'", text.replace('\'', "''")),
        (Kind::PowerShell, Quoting::Weak) => format!("\"{}\"", text.replace('"', "`\"")),
        (Kind::Posix, Quoting::Strong) => format!("'{}'", text.replace('\'', "'\\''")),
        (Kind::Posix, Quoting::Weak) => format!("\"{}\"", text.replace('"', "\\\"")),
    }
}

/// Where a program is, by its name. One inside the project does not count: a project must not choose what starts under
/// the name of a well-known program.
pub(crate) fn find_program(name: &str, places: &Places) -> Option<Located> {
    // Programs of npm, such as pnpm, are such files on Windows.
    let script = || locate(&format!("{name}.cmd"), places).filter(|_| cfg!(windows) && !name.contains('.'));
    locate(name, places).or_else(script)
}

pub(crate) fn places(project: &Path) -> Places {
    Places::of_this_computer(vec![project.to_path_buf()])
}
