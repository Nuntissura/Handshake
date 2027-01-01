use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{helper, language, Helper, Launch};

/// Beside the versions of an installed helper: which of them counts.
pub const INSTALLED_FILE: &str = "installed.json";

/// The contents of [`INSTALLED_FILE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    pub version: String,
    /// The program or script, from the folder of the helper on.
    pub file: PathBuf,
    /// The one before it, to go back to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Box<Installed>>,
}

impl Installed {
    /// What we installed of `helper` below `helpers_folder`.
    pub fn read(helpers_folder: &Path, helper: &Helper) -> Option<Self> {
        let text = std::fs::read(helpers_folder.join(helper.id).join(INSTALLED_FILE)).ok()?;
        serde_json::from_slice(&text).ok()
    }
}

/// Where to look.
#[derive(Debug, Clone, Default)]
pub struct Places {
    /// The folder in which Handshake installs helpers.
    pub helpers_folder: Option<PathBuf>,
    /// The PATH variable.
    pub path: Option<OsString>,
    /// Nothing inside these folders is used: a project could bring its own false helper.
    pub projects: Vec<PathBuf>,
}

impl Places {
    /// The PATH of Handshake, without a folder of our own.
    pub fn of_this_computer() -> Self {
        Self { path: std::env::var_os("PATH"), ..Self::default() }
    }

    fn allows(&self, file: &Path) -> bool {
        file.is_absolute() && !self.projects.iter().any(|project| file.starts_with(project))
    }

    fn on_path(&self, name: &str) -> Option<PathBuf> {
        let folders = std::env::split_paths(self.path.as_deref().unwrap_or(OsStr::new("")));
        // What a program of the Microsoft Store starts cannot be stopped, so it does not count.
        let from_store = |folder: &PathBuf| folder.iter().any(|part| part.eq_ignore_ascii_case("WindowsApps"));
        folders.filter(|folder| !from_store(folder)).filter_map(|folder| program_in(&folder, name)).find(|file| self.allows(file))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Handshake installed it, when a person agreed.
    Handshake,
    /// It was on the computer.
    Computer,
}

/// An installed helper. That it is there does not yet say that it works.
#[derive(Debug, Clone)]
pub struct Found {
    pub helper: &'static Helper,
    /// What to start. For a script this is PowerShell.
    pub program: PathBuf,
    /// The arguments that make it a language server.
    pub args: Vec<OsString>,
    /// The file of the helper itself.
    pub file: PathBuf,
    pub origin: Origin,
}

/// Looks at the one that Handshake installed first: a person chose it.
pub fn find(helper: &'static Helper, places: &Places) -> Option<Found> {
    let ours = places.helpers_folder.as_deref().and_then(|folder| {
        let installed = Installed::read(folder, helper)?;
        Some(folder.join(helper.id).join(installed.file)).filter(|file| file.is_file())
    });
    let (file, origin) = match ours {
        Some(file) => (file, Origin::Handshake),
        None => (on_this_computer(helper, places)?, Origin::Computer),
    };
    let (program, args) = match helper.launch {
        Launch::Program(args) => (file.clone(), args.iter().map(Into::into).collect()),
        Launch::Other => (file.clone(), Vec::new()),
        Launch::PowerShell(args) => {
            let shell = places.on_path("pwsh").or_else(|| places.on_path("powershell"))?;
            let mut all: Vec<OsString> = ["-NoLogo", "-NoProfile", "-NonInteractive", "-File"].map(Into::into).into();
            all.push(file.clone().into());
            all.extend(args.iter().map(Into::into));
            (shell, all)
        }
    };
    Some(Found { helper, program, args, file, origin })
}

fn on_this_computer(helper: &Helper, places: &Places) -> Option<PathBuf> {
    places.on_path(helper.file).or_else(|| {
        let folders = helper.folders.iter().filter_map(|(variable, below)| {
            let base = PathBuf::from(std::env::var_os(variable)?);
            program_in(&base.join(below), helper.file)
        });
        folders.into_iter().find(|file| places.allows(file))
    })
}

/// The language servers for a language: of each group the first installed one.
pub fn servers_for(language_id: &str, places: &Places) -> Vec<Found> {
    let groups = language(language_id).map_or(&[][..], |language| language.servers);
    let first = |group: &&[&str]| group.iter().find_map(|id| find(helper(id)?, places));
    groups.iter().filter_map(first).collect()
}

/// Only real programs: a `.cmd` of Node starts a shell, and what we start must be the program that we stop.
fn program_in(folder: &Path, name: &str) -> Option<PathBuf> {
    let file = if cfg!(windows) && !name.contains('.') {
        folder.join(format!("{name}.exe"))
    } else {
        folder.join(name)
    };
    file.is_file().then_some(file)
}
