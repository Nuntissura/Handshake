//! Tasks that a project has without a tasks.json. Files are only read here; nothing is started.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::Task;

/// All tasks found in a project folder, in the order Cargo, npm, TypeScript. What could not be read is in the second
/// list.
pub fn detect_tasks(folder: &Path) -> (Vec<Task>, Vec<String>) {
    let mut problems = Vec::new();
    let mut tasks = Vec::new();
    for found in [cargo(folder), npm(folder), typescript(folder)] {
        match found {
            Ok(found) => tasks.extend(found),
            Err(problem) => problems.push(problem),
        }
    }
    (tasks, problems)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Manifest {
    pub package: Option<Package>,
    workspace: Option<Workspace>,
    bin: Vec<Target>,
    example: Vec<Target>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct Package {
    pub name: String,
    default_run: Option<String>,
    autobins: Option<bool>,
    autoexamples: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Workspace {
    members: Vec<String>,
    exclude: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Target {
    name: Option<String>,
}

impl Manifest {
    pub(crate) fn read(file: &Path) -> Result<Option<Self>, String> {
        let text = match fs::read_to_string(file) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{} cannot be read: {error}", file.display())),
        };
        toml::from_str(&text).map(Some).map_err(|error| format!("{}: {}", file.display(), error.message()))
    }

    /// The programs or examples of a package: those it names, and the files where Cargo looks for more.
    fn targets(&self, folder: &Path, named: &[Target], found: bool, places: &str) -> Vec<String> {
        let mut names: Vec<String> = named.iter().filter_map(|target| target.name.clone()).collect();
        let files = fs::read_dir(folder.join(places)).into_iter().flatten().flatten().filter(|_| found);
        for path in files.map(|entry| entry.path()) {
            let is_target = path.extension().is_some_and(|extension| extension == "rs") || path.join("main.rs").is_file();
            names.extend(path.file_stem().filter(|_| is_target).map(|name| name.to_string_lossy().into_owned()));
        }
        names.sort();
        names.dedup();
        names
    }
}

fn cargo(folder: &Path) -> Result<Vec<Task>, String> {
    let Some(root) = Manifest::read(&folder.join("Cargo.toml"))? else { return Ok(Vec::new()) };
    let mut tasks = Vec::new();
    for (command, group) in [("build", "build"), ("check", "build"), ("test", "test"), ("clippy", "build"), ("clean", "clean")] {
        let mut fields = json!({ "type": "cargo", "command": command, "group": group });
        if command == "test" || command == "clean" {
            // For the whole workspace, not only for the package in this folder.
            fields["args"] = json!(if root.workspace.is_some() && command == "test" { vec!["--workspace"] } else { vec![] });
        }
        tasks.push(task(fields, "cargo")?);
    }
    let mut packages = Vec::new();
    for member in members(folder, root.workspace.as_ref()) {
        // A member that cannot be read does not hide the others; Cargo itself reports it when it runs.
        if let Ok(Some(manifest)) = Manifest::read(&member.join("Cargo.toml")) {
            packages.push((member, manifest));
        }
    }
    packages.insert(0, (folder.to_path_buf(), root));
    for (place, manifest) in &packages {
        let Some(package) = &manifest.package else { continue };
        let mut programs = manifest.targets(place, &manifest.bin, package.autobins != Some(false), "src/bin");
        if place.join("src/main.rs").is_file() && !programs.contains(&package.name) && package.autobins != Some(false) {
            programs.insert(0, package.name.clone());
        }
        // The one that `cargo run` takes stands first.
        programs.sort_by_key(|name| Some(name) != package.default_run.as_ref());
        for program in programs {
            tasks.push(task(json!({ "type": "cargo", "command": "run", "args": ["-p", package.name, "--bin", program] }), "cargo")?);
        }
        for example in manifest.targets(place, &manifest.example, package.autoexamples != Some(false), "examples") {
            let args = json!(["-p", package.name, "--example", example]);
            tasks.push(task(json!({ "type": "cargo", "command": "run", "args": args }), "cargo")?);
        }
    }
    Ok(tasks)
}

fn members(folder: &Path, workspace: Option<&Workspace>) -> Vec<PathBuf> {
    let Some(workspace) = workspace else { return Vec::new() };
    let root = glob::Pattern::escape(&folder.to_string_lossy());
    let mut found: Vec<PathBuf> = workspace
        .members
        .iter()
        .filter_map(|member| glob::glob(&format!("{root}/{member}")).ok())
        .flat_map(|paths| paths.flatten())
        .filter(|path| path.is_dir() && !workspace.exclude.iter().any(|other| path.starts_with(folder.join(other))))
        .collect();
    found.sort();
    found.dedup();
    found
}

/// The scripts of package.json, run by the package manager whose lock file is there.
fn npm(folder: &Path) -> Result<Vec<Task>, String> {
    let Some(package) = crate::settings_file::read(&folder.join("package.json"))? else { return Ok(Vec::new()) };
    let named = package.get("packageManager").and_then(Value::as_str).and_then(|name| name.split('@').next());
    let by_lock = [("pnpm-lock.yaml", "pnpm"), ("yarn.lock", "yarn"), ("bun.lock", "bun"), ("bun.lockb", "bun")];
    let locked = || by_lock.iter().find(|(file, _)| folder.join(file).is_file()).map(|(_, manager)| *manager);
    let manager = named.filter(|name| ["npm", "pnpm", "yarn", "bun"].contains(name)).or_else(locked).unwrap_or("npm");
    let scripts = package.get("scripts").and_then(Value::as_object).into_iter().flatten();
    scripts
        .map(|(script, command)| {
            let mut fields = json!({ "type": "npm", "script": script, "detail": command, "packageManager": manager });
            match script.as_str() {
                "build" | "compile" | "watch" => fields["group"] = "build".into(),
                "test" => fields["group"] = "test".into(),
                _ => {}
            }
            task(fields, "npm")
        })
        .collect()
}

/// Only with the compiler of the project itself.
fn typescript(folder: &Path) -> Result<Vec<Task>, String> {
    if !folder.join("tsconfig.json").is_file() || !folder.join("node_modules/.bin/tsc").is_file() {
        return Ok(Vec::new());
    }
    ["build", "watch"]
        .into_iter()
        .map(|option| {
            let fields = json!({ "type": "typescript", "tsconfig": "tsconfig.json", "option": option, "group": "build",
                "isBackground": option == "watch" });
            task(fields, "tsc")
        })
        .collect()
}

pub(crate) fn task(fields: Value, source: &str) -> Result<Task, String> {
    let fields: Map<String, Value> = fields.as_object().cloned().unwrap_or_default();
    Task::from_fields(fields, source)
}
