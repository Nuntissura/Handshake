use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::detect::{task, Manifest};
use crate::shell::find_program;
use crate::{Configuration, Task};

/// "Run this file": a task for the open file, or why there is none. `python` is the one of the project, if it has one.
pub fn run_file(file: &Path, project: &Path, python: Option<&Path>) -> Result<Task, String> {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let path = file.to_string_lossy();
    let (command, args, matcher) = match extension(file).as_str() {
        "rs" => {
            let args = cargo_target(file, project)?;
            ("cargo".to_owned(), args.run, json!(["$rustc", "$rust-panic"]))
        }
        "py" | "pyw" => {
            let found = python.map(Path::to_path_buf).or_else(|| find_python(project)).ok_or("Python was not found")?;
            (found.to_string_lossy().into_owned(), vec![path.into_owned()], Value::Null)
        }
        // Node.js itself leaves out the types of TypeScript.
        "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" => ("node".to_owned(), vec![path.into_owned()], Value::Null),
        "ps1" => {
            let shell = if find_program("pwsh", project).is_some() { "pwsh" } else { "powershell" };
            (shell.to_owned(), vec!["-NoLogo".to_owned(), "-File".to_owned(), path.into_owned()], Value::Null)
        }
        "bat" | "cmd" if cfg!(windows) => (path.into_owned(), vec![], Value::Null),
        "sh" => ("bash".to_owned(), vec![path.into_owned()], Value::Null),
        "go" => ("go".to_owned(), vec!["run".to_owned(), path.into_owned()], json!("$go")),
        _ => return Err(format!("there is no way to run {name}")),
    };
    let fields = json!({
        "label": format!("Run {name}"),
        "type": "process",
        "command": command,
        "args": args,
        "problemMatcher": matcher,
    });
    task(fields, "file")
}

/// "Debug this file": a launch configuration for the open file, or why there is none.
pub fn debug_file(file: &Path, project: &Path) -> Result<Configuration, String> {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let path = file.to_string_lossy();
    let folder = project.to_string_lossy();
    let mut fields = match extension(file).as_str() {
        // `cargo` is filled in by a build: see `CargoBuild`.
        "rs" => json!({ "type": "lldb", "cargo": { "args": cargo_target(file, project)?.build }, "cwd": folder }),
        "py" | "pyw" => json!({ "type": "debugpy", "program": path, "console": "internalConsole", "cwd": folder }),
        "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" => json!({ "type": "node", "program": path, "cwd": folder }),
        _ => return Err(format!("there is no debugger for {name}")),
    };
    fields["name"] = format!("Debug {name}").into();
    fields["request"] = "launch".into();
    Configuration::from_fields(fields.as_object().cloned().unwrap_or_else(Map::new))
}

/// The Python of the project: its virtual environment, as far as it is in the usual folders.
pub fn project_python(project: &Path) -> Option<PathBuf> {
    let inside = if cfg!(windows) { "Scripts/python.exe" } else { "bin/python" };
    [".venv", "venv", "env"].iter().map(|folder| project.join(folder).join(inside)).find(|path| path.is_file())
}

fn find_python(project: &Path) -> Option<PathBuf> {
    // On Windows `python3` may be a link that only opens the store.
    let names = if cfg!(windows) { ["python", "python3"] } else { ["python3", "python"] };
    project_python(project).or_else(|| names.iter().find_map(|name| find_program(name, project)))
}

fn extension(file: &Path) -> String {
    file.extension().unwrap_or_default().to_string_lossy().to_lowercase()
}

struct CargoTarget {
    run: Vec<String>,
    build: Vec<String>,
}

/// Which program, example or test a Rust file is.
fn cargo_target(file: &Path, project: &Path) -> Result<CargoTarget, String> {
    let none = || "this file is not in a Cargo package".to_owned();
    let folder = file.ancestors().skip(1).find(|folder| folder.join("Cargo.toml").is_file());
    let folder = folder.filter(|folder| folder.starts_with(project)).ok_or_else(none)?;
    let manifest_file = folder.join("Cargo.toml");
    let package = Manifest::read(&manifest_file)?.and_then(|manifest| manifest.package).ok_or_else(none)?.name;
    let inside = file.strip_prefix(folder).map_err(|_| none())?;
    let parts: Vec<String> = inside.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect();
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    let stem = |name: &str| name.trim_end_matches(".rs").to_owned();
    let (kind, name) = match parts.as_slice() {
        ["src", "main.rs"] => ("--bin", package.clone()),
        ["src", "bin", name] | ["src", "bin", name, "main.rs"] => ("--bin", stem(name)),
        ["examples", name] | ["examples", name, "main.rs"] => ("--example", stem(name)),
        ["tests", name] | ["tests", name, "main.rs"] => ("--test", stem(name)),
        ["src", ..] if folder.join("src/main.rs").is_file() && !folder.join("src/lib.rs").is_file() => ("--bin", package.clone()),
        _ => return Err("this file is part of a library; run a program or a test that uses it".to_owned()),
    };
    let common = ["--manifest-path", &manifest_file.to_string_lossy(), "-p", &package, kind, &name].map(str::to_owned);
    let with = |start: &[&str]| start.iter().map(|word| (*word).to_owned()).chain(common.clone()).collect();
    Ok(match kind {
        "--test" => CargoTarget { run: with(&["test"]), build: with(&["test", "--no-run"]) },
        _ => CargoTarget { run: with(&["run"]), build: with(&["build"]) },
    })
}
