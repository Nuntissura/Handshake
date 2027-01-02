use std::ffi::OsString;
use std::path::PathBuf;

use handshake_dependencies::{locate, Origin, Places, WORKSPACES};

use crate::{helper, language, Helper, Launch};

/// A helper that is on this computer. That it is there does not yet say that it works.
#[derive(Debug, Clone)]
pub struct Found {
    pub helper: &'static Helper,
    /// What to start. For a script this is PowerShell.
    pub program: PathBuf,
    /// The arguments that make it a language server.
    pub args: Vec<OsString>,
    /// In which each project gets a folder, for `{work}` in the arguments.
    pub work: PathBuf,
    /// The PATH to start it with, so that it finds what it needs itself.
    pub path: OsString,
    /// The file of the helper itself.
    pub file: PathBuf,
    pub origin: Origin,
}

pub fn find(helper: &'static Helper, places: &Places) -> Option<Found> {
    let located = locate(helper.id, places)?;
    let path = located.path(places);
    let (program, args) = match helper.launch {
        Launch::Program(args) => (located.file.clone(), args.iter().map(Into::into).collect()),
        Launch::PowerShell(args) => {
            let shell = locate("pwsh", places).or_else(|| locate("powershell", places))?;
            let mut all: Vec<OsString> = ["-NoLogo", "-NoProfile", "-NonInteractive", "-File"].map(Into::into).into();
            all.push(located.file.clone().into());
            all.extend(args.iter().map(Into::into));
            (shell.file, all)
        }
        Launch::With(runner, args) => {
            let all = std::iter::once(located.file.clone().into()).chain(args.iter().map(Into::into));
            (locate(runner, places)?.file, all.collect())
        }
    };
    let work = places.folder.clone().unwrap_or_else(std::env::temp_dir).join(WORKSPACES).join(helper.id);
    Some(Found { helper, program, args, work, path, file: located.file, origin: located.origin })
}

/// The language servers for a language: of each group the first one that is here.
pub fn servers_for(language_id: &str, places: &Places) -> Vec<Found> {
    let groups = language(language_id).map_or(&[][..], |language| language.servers);
    let first = |group: &&[&str]| group.iter().find_map(|id| find(helper(id)?, places));
    groups.iter().filter_map(first).collect()
}
