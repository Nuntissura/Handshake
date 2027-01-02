//! How the shell of a new terminal is started: the one the person chose, or the one of this computer.
//!
//! The choice starts a program with the rights of the person's Windows user. So it is read only from a request that
//! passed the rights of `open`, and nothing else in the product fills it in.

use std::path::Path;

use serde::Deserialize;
use uuid::Uuid;

use crate::terminal::pty::MARK_VARIABLE;

/// What an app asks for. `None` in the request leaves the shell to this computer.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shell {
    /// The full name of an executable file.
    program: String,
    #[serde(default)]
    args: Vec<String>,
    /// Added to the environment of the person.
    #[serde(default)]
    env: Vec<(String, String)>,
    /// PowerShell only: what it runs before its first prompt.
    #[serde(default)]
    startup: Option<String>,
}

#[derive(Default)]
pub struct Start {
    /// `None` is the login shell of a system other than Windows.
    pub program: Option<String>,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Windows allows 32767 characters for a command line.
const MAX_COMMAND_LINE: usize = 24 * 1024;
const MAX_ENVIRONMENT: usize = 32 * 1024;
const MAX_VARIABLES: usize = 128;

/// Names that decide which system files and which extra code a program loads, and those of Handshake itself.
const KEPT: [&str; 7] =
    ["SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "COMSPEC", "__COMPAT_LAYER", "DOTNET_STARTUP_HOOKS", "PSMODULEPATH"];
const KEPT_STARTS: [&str; 5] = ["HANDSHAKE_", "COR_", "CORECLR_", "LD_", "DYLD_"];

fn is_one_of(program: &str, names: &[&str]) -> bool {
    let name = Path::new(program).file_stem().and_then(|name| name.to_str());
    name.is_some_and(|name| names.iter().any(|one| name.eq_ignore_ascii_case(one)))
}

fn is_powershell(program: &str) -> bool {
    is_one_of(program, &["pwsh", "powershell"])
}

/// A new secret for the marks of a shell whose start script takes it out of the environment again.
fn mark(program: &str) -> Option<(String, String)> {
    let takes_it = is_powershell(program) || is_one_of(program, &["bash", "wsl"]);
    takes_it.then(|| (MARK_VARIABLE.to_owned(), format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())))
}

/// Whether PowerShell takes everything behind this argument as a command or a file, so that nothing could follow it.
fn ends_arguments(arg: &str) -> bool {
    let Some(name) = arg.strip_prefix(['-', '/', '\u{2013}', '\u{2014}', '\u{2015}']) else {
        return false;
    };
    let name = name.trim_start_matches('-').to_ascii_lowercase();
    !name.is_empty()
        && (matches!(name.as_str(), "ec" | "cwa")
            || ["command", "commandwithargs", "file", "encodedcommand"].iter().any(|whole| whole.starts_with(&name)))
}

fn may_set(name: &str, value: &str) -> bool {
    let upper = name.to_uppercase();
    !name.is_empty()
        && !name.contains(['=', '\0'])
        && !value.contains('\0')
        && !KEPT.contains(&upper.as_str())
        && !KEPT_STARTS.iter().any(|start| upper.starts_with(start))
}

fn is_program(program: &str) -> bool {
    let file = Path::new(program);
    // Windows would hand a batch file to cmd.exe, which reads the arguments by other rules.
    let kind = !cfg!(windows)
        || file.extension().is_some_and(|kind| kind.eq_ignore_ascii_case("exe"));
    kind && file.is_absolute() && file.is_file()
}

impl Shell {
    /// The reason is for the log. It names no value: those can hold secrets.
    pub fn start(self) -> Result<Start, &'static str> {
        if !is_program(&self.program) {
            return Err("the shell is not an executable file with a full name");
        }
        let length = |text: &String| text.len();
        let startup = self.startup.unwrap_or_default();
        let typed = self.args.iter().map(length).sum::<usize>() + startup.len();
        if typed > MAX_COMMAND_LINE || self.args.iter().any(|arg| arg.contains('\0')) || startup.contains('\0') {
            return Err("the arguments of the shell are too long or hold a NUL");
        }
        let held = self.env.iter().map(|(name, value)| name.len() + value.len()).sum::<usize>();
        if self.env.len() > MAX_VARIABLES || held > MAX_ENVIRONMENT {
            return Err("the environment for the shell is too large");
        }
        if !self.env.iter().all(|(name, value)| may_set(name, value)) {
            return Err("a variable for the shell is not one that may be set");
        }
        let mut args = self.args;
        if is_powershell(&self.program) {
            if args.iter().any(|arg| ends_arguments(arg)) {
                return Err("a command for PowerShell belongs in `startup`");
            }
            args.extend(report_commands(&startup)?);
        } else if !startup.is_empty() {
            return Err("only PowerShell takes a `startup`");
        }
        let mut env = self.env;
        env.extend(mark(&self.program));
        Ok(Start { program: Some(self.program), args, env })
    }
}

/// The shell of this computer, reporting its commands where it can.
pub fn default() -> Start {
    #[cfg(windows)]
    {
        let program = crate::terminal::pty::default_shell();
        let args = if is_powershell(&program) { report_commands("").unwrap_or_default() } else { Vec::new() };
        let env = mark(&program).into_iter().collect();
        Start { program: Some(program), args, env }
    }
    #[cfg(not(windows))]
    {
        Start::default()
    }
}

/// The last arguments of a PowerShell: first it learns to report its commands, then it runs `startup`.
fn report_commands(startup: &str) -> Result<Vec<String>, &'static str> {
    // The script is one quoted argument.
    if startup.contains('"') {
        return Err("`startup` holds a double quote");
    }
    Ok(vec!["-NoExit".to_owned(), "-Command".to_owned(), format!("{}; {startup}", super::command_log::REPORT)])
}
