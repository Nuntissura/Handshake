use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::choices::Choices;
use crate::{item, Installed, Item, LIST};

/// Where programs also are when they are not on the PATH: a variable of the environment and a folder below it.
const ALSO_IN: [(&str, &str); 10] = [
    ("USERPROFILE", ".cargo/bin"),
    ("USERPROFILE", "go/bin"),
    ("ProgramFiles", "Go/bin"),
    ("ProgramFiles", "dotnet"),
    ("ProgramFiles", "Git/cmd"),
    ("ProgramFiles", "Git/bin"),
    ("ProgramFiles", "nodejs"),
    ("ProgramFiles", "LLVM/bin"),
    ("ProgramFiles", "CMake/bin"),
    ("ProgramFiles", "PowerShell/7"),
];

/// The folder in the one of Handshake for the schemas of JSON and YAML files that it fetched. They go with it.
pub const SCHEMAS: &str = "schemas";

/// The folder beside it for what a helper program works out about a project, such as an index.
pub const WORKSPACES: &str = "workspaces";

/// Where to look.
#[derive(Debug, Clone, Default)]
pub struct Places {
    /// The folder in which Handshake installs.
    pub folder: Option<PathBuf>,
    /// The PATH variable.
    pub path: Option<OsString>,
    /// The folders that are open. Nothing inside them is used: a project could bring its own false program.
    pub projects: Vec<PathBuf>,
}

/// The data folder of Handshake: the one in `HANDSHAKE_DATA_DIR`, else the usual one of this person.
pub fn data_folder() -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    let usual = || {
        if cfg!(windows) {
            set("LOCALAPPDATA")
        } else if cfg!(target_os = "macos") {
            set("HOME").map(|home| home.join("Library/Application Support"))
        } else {
            set("XDG_DATA_HOME").or_else(|| set("HOME").map(|home| home.join(".local/share")))
        }
    };
    let data = set("HANDSHAKE_DATA_DIR").or_else(|| usual().map(|folder| folder.join("handshake")))?;
    data.is_absolute().then_some(data)
}

/// `dependencies` in the data folder of Handshake.
pub fn default_folder() -> Option<PathBuf> {
    data_folder().map(|data| data.join("dependencies"))
}

/// What a program of the Microsoft Store starts cannot be stopped.
pub(crate) fn is_from_store(path: &Path) -> bool {
    path.iter().any(|part| part.eq_ignore_ascii_case("WindowsApps"))
}

impl Places {
    /// The usual folder of Handshake and the PATH.
    pub fn of_this_computer(projects: Vec<PathBuf>) -> Self {
        Self { folder: default_folder(), path: std::env::var_os("PATH"), projects }
    }

    fn allows(&self, file: &Path) -> bool {
        file.is_absolute()
            && file.is_file()
            && !is_from_store(file)
            && !self.projects.iter().any(|project| is_inside(file, project))
    }
}

/// Also when the names differ in capitals, or when a link leads into the folder or out of it.
fn is_inside(file: &Path, folder: &Path) -> bool {
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let folder = real(folder);
    real(file).starts_with(&folder) || file.ancestors().skip(1).any(|above| real(above) == folder)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The person chose this copy.
    Chosen,
    /// Handshake installed it.
    Handshake,
    /// It was on this computer.
    Computer,
}

/// That it is here does not say that it works.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Located {
    /// The absolute path of the program, script or start file.
    pub file: PathBuf,
    pub origin: Origin,
    /// Only known for ours.
    pub version: Option<String>,
    #[serde(skip)]
    item: Option<&'static Item>,
}

/// Where a program is, by its name without `.exe`: `git`, `bash`, `node`, `python`, `cargo`, `clang`, `pwsh`, and every name
/// in [`LIST`]. One that is not in the list is only looked for on the PATH. A chosen copy that is gone does not count.
pub fn locate(program: &str, places: &Places) -> Option<Located> {
    let item = LIST.iter().find(|item| item.program(program).is_some());
    if let (Some(item), Some(folder)) = (item, &places.folder) {
        let chosen = Choices::read(folder).own.remove(&item.id).and_then(|first| beside(item, &first, program));
        if let Some(file) = chosen.filter(|file| places.allows(file)) {
            return Some(Located { file, origin: Origin::Chosen, version: None, item: Some(item) });
        }
        if let Some(installed) = Installed::read(folder, &item.id) {
            let file = installed.programs.get(program).map(|file| folder.join(&item.id).join(&installed.folder).join(file));
            if let Some(file) = file.filter(|file| places.allows(file)) {
                let version = Some(installed.version);
                return Some(Located { file, origin: Origin::Handshake, version, item: Some(item) });
            }
        }
    }
    let file = on_path(program, item, places)?;
    Some(Located { file, origin: Origin::Computer, version: None, item })
}

/// A copy of an item that the person already has, to offer it before a download. To use it: [`choose_own`](crate::choose_own).
pub fn on_this_computer(id: &str, places: &Places) -> Option<PathBuf> {
    let item = item(id)?;
    on_path(&item.programs.first()?.name, Some(item), places)
}

impl Located {
    /// The PATH to start it with: its own folder and what it needs come first. `cargo` finds its `rustc` in this way.
    pub fn path(&self, places: &Places) -> OsString {
        let mut folders = match self.origin {
            Origin::Computer => Vec::new(),
            _ => self.item.map(|item| folders_of(item, places)).unwrap_or_default(),
        };
        for needed in self.item.iter().flat_map(|item| &item.needs).filter_map(|id| item(id)) {
            folders.extend(folders_of(needed, places));
        }
        joined(folders, places, true)
    }
}

/// The PATH for a terminal or a command line of the person: first their own, then ours for what they do not have.
pub fn shell_path(places: &Places) -> OsString {
    joined(LIST.iter().flat_map(|item| folders_of(item, places)).collect(), places, false)
}

/// The folders of the programs of an item, when it is a chosen copy or ours.
fn folders_of(item: &Item, places: &Places) -> Vec<PathBuf> {
    let located = item.programs.iter().filter(|program| is_program(program.file_name())).filter_map(|program| {
        locate(&program.name, places).filter(|located| located.origin != Origin::Computer)
    });
    let mut folders: Vec<PathBuf> = located.filter_map(|located| Some(located.file.parent()?.to_owned())).collect();
    folders.dedup();
    folders
}

fn is_program(file: &str) -> bool {
    file.ends_with(".exe") || file.ends_with(".cmd")
}

fn joined(ours: Vec<PathBuf>, places: &Places, ours_first: bool) -> OsString {
    let theirs: Vec<PathBuf> = std::env::split_paths(places.path.as_deref().unwrap_or(OsStr::new(""))).collect();
    let all = if ours_first { [ours, theirs] } else { [theirs, ours] };
    let mut folders: Vec<PathBuf> = Vec::new();
    for folder in all.into_iter().flatten() {
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    std::env::join_paths(folders).unwrap_or_else(|_| places.path.clone().unwrap_or_default())
}

/// Another program of the same copy, when `first` is its first program.
fn beside(item: &Item, first: &Path, program: &str) -> Option<PathBuf> {
    let (main, wanted) = (item.programs.first()?, item.program(program)?);
    if main == wanted {
        return Some(first.to_owned());
    }
    let same_folder = first.with_file_name(wanted.file_name());
    let depth = Path::new(&main.file).components().count();
    let in_package = first.ancestors().nth(depth).map(|top| top.join(&wanted.file));
    [in_package, Some(same_folder)].into_iter().flatten().find(|file| file.is_file())
}

fn on_path(program: &str, item: Option<&Item>, places: &Places) -> Option<PathBuf> {
    // A `.cmd` starts a shell, and what we start must be the program that we stop, so only the list can name one.
    let listed = item.and_then(|item| item.program(program));
    // A script or a data file is looked for by its path in a package; on the PATH its bare name can be anything.
    if listed.is_some_and(|program| !is_program(program.file_name())) {
        return None;
    }
    let name = match listed {
        // In a package it can have a longer name, such as `oxlint-x86_64-pc-windows-msvc.exe`.
        Some(listed) if cfg!(windows) && !listed.file_name().ends_with(".exe") => listed.file_name().to_owned(),
        _ if cfg!(windows) && !program.contains('.') => format!("{program}.exe"),
        _ => program.to_owned(),
    };
    let path = std::env::split_paths(places.path.as_deref().unwrap_or(OsStr::new("")));
    let also = ALSO_IN.iter().filter_map(|(variable, below)| Some(PathBuf::from(std::env::var_os(variable)?).join(below)));
    // The `bash` in System32 is the one of the Linux subsystem.
    let linux = |folder: &PathBuf| program == "bash" && folder.iter().any(|part| part.eq_ignore_ascii_case("System32"));
    path.chain(also).filter(|folder| !linux(folder)).map(|folder| folder.join(&name)).find(|file| places.allows(file))
}
