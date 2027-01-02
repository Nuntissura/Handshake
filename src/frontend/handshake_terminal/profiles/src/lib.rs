//! The shells a person can open a terminal with, and how each is started so that it marks its commands.

mod find;
mod integration;
mod outside;
mod quote;

use std::path::{Path, PathBuf};

use handshake_dependencies::shell_path;
use serde::{Deserialize, Serialize};

pub use find::installed;
pub use handshake_dependencies::Places;
pub use outside::open_outside;
pub use quote::{change_folder, folder_on_this_computer, quote_path, run_file};

/// Decides how a shell is told to mark its commands and how names are quoted for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Shell {
    PowerShell,
    Cmd,
    /// Bash of Git for Windows, or of the system itself elsewhere.
    Bash,
    /// The ordinary shell of a Linux distribution in Windows.
    Wsl,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub shell: Shell,
    pub program: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    /// Off when a shell does not get along with the marks.
    #[serde(default = "yes")]
    pub marks_commands: bool,
}

fn yes() -> bool {
    true
}

/// What a person set. Their own profiles come before the installed shells and replace one with the same name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileSettings {
    pub profiles: Vec<Profile>,
    /// Name of the profile for a new terminal. Without one it is the first of the installed shells.
    pub default: Option<String>,
    /// Off when no shell may be told to mark its commands.
    pub marks_commands: bool,
}

impl Default for ProfileSettings {
    fn default() -> Self {
        Self { profiles: Vec::new(), default: None, marks_commands: true }
    }
}

impl ProfileSettings {
    /// All profiles to choose from.
    pub fn all(&self, places: &Places) -> Vec<Profile> {
        let mut all = self.profiles.clone();
        all.extend(find::found(places).into_iter().filter(|found| self.profiles.iter().all(|own| own.name != found.name)));
        all.into_iter().map(|profile| self.marked(profile)).collect()
    }

    fn marked(&self, profile: Profile) -> Profile {
        Profile { marks_commands: profile.marks_commands && self.marks_commands, ..profile }
    }

    /// `None` leaves the shell to the backend: nothing was found here, or the chosen one is gone.
    pub fn default_profile(&self, places: &Places) -> Option<Profile> {
        match self.default.as_deref() {
            Some(name) => self.all(places).into_iter().find(|profile| profile.name == name),
            None => find::found(places).into_iter().next().map(|profile| self.marked(profile)),
        }
    }
}

/// How the backend has to start a shell.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
    /// Added to the environment of the person.
    pub env: Vec<(String, String)>,
    /// PowerShell only: text it runs before the first prompt, behind Handshake's own report of the command lines. It has
    /// no double quotes, because it becomes part of one quoted argument.
    pub startup: Option<String>,
}

impl Profile {
    /// The error says why this profile cannot be started.
    pub fn launch(&self, places: &Places) -> Result<Launch, String> {
        self.may_start(places)?;
        let program = self.program.to_str().ok_or("the name of the shell cannot be written as text")?.to_owned();
        let mut launch = Launch { program, args: self.args.clone(), env: self.env.clone(), startup: None };
        let own = match self.shell {
            Shell::PowerShell => own_commands(&mut launch.args)?,
            _ => None,
        };
        if self.marks_commands {
            integration::add(self.shell, &mut launch);
        }
        if let Some(own) = own {
            launch.startup = Some(launch.startup.take().map_or(own.clone(), |marks| format!("{marks}; {own}")));
        }
        launch.env = self.environment(places, launch.env);
        Ok(launch)
    }

    /// A project could bring its own false shell, and a setting can have found this one before the project was open.
    fn may_start(&self, places: &Places) -> Result<(), String> {
        let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let program = real(&self.program);
        if places.projects.iter().any(|project| program.starts_with(real(project))) {
            return Err(format!("the program of {} is inside an open folder, and such a program is never started", self.name));
        }
        Ok(())
    }

    /// Adds the PATH on which the programs of Handshake come behind those of the person. One that the person set stays.
    fn environment(&self, places: &Places, mut env: Vec<(String, String)>) -> Vec<(String, String)> {
        if !env.iter().any(|(name, _)| name.eq_ignore_ascii_case("PATH")) {
            // A PATH that is no text cannot be sent; then the shell keeps the one it would get anyway.
            env.extend(shell_path(places).into_string().ok().map(|path| ("PATH".to_owned(), path)));
        }
        env
    }
}

/// Takes a command or a script file out of the arguments for PowerShell. It would be the last thing PowerShell reads
/// there, and the backend adds its own.
fn own_commands(args: &mut Vec<String>) -> Result<Option<String>, String> {
    let names = |arg: &str, whole: &str| {
        let name = arg.strip_prefix(['-', '/']).unwrap_or_default().to_ascii_lowercase();
        !name.is_empty() && whole.starts_with(&name)
    };
    if args.iter().any(|arg| names(arg, "encodedcommand") || arg.eq_ignore_ascii_case("-ec")) {
        return Err("PowerShell cannot be started with an encoded command here; write it as a plain one".to_owned());
    }
    let Some(at) = args.iter().position(|arg| names(arg, "command") || names(arg, "file")) else {
        return Ok(None);
    };
    let rest = args.split_off(at);
    let text = if names(&rest[0], "command") {
        rest[1..].join(" ")
    } else {
        let file = rest.get(1).ok_or("the profile names no script file")?;
        let file = quote_path(Shell::PowerShell, std::path::Path::new(file)).ok_or("the script file has no usable name")?;
        // In the scope of the prompt, as PowerShell itself runs a start file.
        format!(". {file} {}", rest[2..].join(" "))
    };
    if text.contains('"') {
        return Err("the start command for PowerShell may hold no double quotes; use single ones".to_owned());
    }
    Ok(Some(text))
}
