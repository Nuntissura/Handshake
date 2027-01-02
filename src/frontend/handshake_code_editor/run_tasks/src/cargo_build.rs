use std::path::PathBuf;

use serde_json::{json, Value};

use crate::detect::task;
use crate::{Configuration, Hidden, Plan, Task, TaskRun};

/// Builds the Rust program that a launch configuration names with `cargo` instead of `program`, as CodeLLDB has it:
/// `"cargo": { "args": ["build", "--bin", "app"], "filter": { "name": "app", "kind": "bin" } }`.
#[derive(Debug, Clone)]
pub struct CargoBuild {
    task: Task,
    name: Option<String>,
    kind: Option<String>,
}

/// A program that a build made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuiltProgram {
    path: PathBuf,
    name: String,
    kinds: Vec<String>,
}

impl CargoBuild {
    /// `None` when the configuration has no `cargo`. Its variables must be filled in.
    pub fn of(configuration: &Configuration) -> Result<Option<Self>, String> {
        let Some(cargo) = configuration.fields.get("cargo") else { return Ok(None) };
        let args = cargo.as_array().or(cargo["args"].as_array()).ok_or("`cargo` has no arguments")?;
        let mut args: Vec<&str> = args.iter().filter_map(Value::as_str).collect();
        // What follows `--` is not for Cargo.
        let end = args.iter().position(|arg| *arg == "--").unwrap_or(args.len());
        args.insert(end, "--message-format=json-diagnostic-rendered-ansi");
        let mut options = json!({ "env": cargo["env"].as_object().cloned().unwrap_or_default() });
        if let Some(folder) = cargo["cwd"].as_str() {
            options["cwd"] = folder.into();
        }
        let mut task = task(
            json!({
                "label": format!("Build for {}", configuration.name),
                "type": "process",
                "command": "cargo",
                "args": args,
                "options": options,
                "group": "build",
                "problemMatcher": "$rustc",
            }),
            "cargo",
        )?;
        task.reports_json = true;
        let filter = |name: &str| cargo["filter"][name].as_str().map(str::to_owned);
        Ok(Some(Self { task, name: filter("name"), kind: filter("kind") }))
    }

    /// Start it like any other plan, and wait until it has ended. `shown` is the same build, of the configuration with
    /// dots for the hidden answers.
    pub fn plan(&self, shown: Self, hidden: Hidden) -> Result<Plan, String> {
        Plan::of_filled(self.task.clone(), shown.task, hidden)
    }

    /// Puts the built program into the configuration. `run` is the ended run of [`Self::plan`].
    pub fn finish(&self, run: &TaskRun, configuration: &mut Configuration) -> Result<(), String> {
        let program = run.read(|state| {
            let fits = |program: &&BuiltProgram| {
                self.name.as_ref().is_none_or(|name| program.name == *name)
                    && self.kind.as_ref().is_none_or(|kind| program.kinds.contains(kind))
            };
            let mut found = state.programs.iter().filter(fits);
            match (found.next(), found.next()) {
                (Some(program), None) => Ok(program.path.clone()),
                (None, _) => Err("the build made no program to debug".to_owned()),
                (Some(one), Some(other)) => Err(format!(
                    "the build made several programs, such as {} and {}: choose one with `filter`",
                    one.name, other.name
                )),
            }
        })?;
        configuration.fields.remove("cargo");
        configuration.fields.insert("program".to_owned(), program.to_string_lossy().into());
        // With this CodeLLDB shows a `String` as a text and a `Vec` as a list, and knows a panic.
        let languages = configuration.fields.entry("sourceLanguages").or_insert_with(|| json!([]));
        if let Some(languages) = languages.as_array_mut().filter(|languages| !languages.iter().any(|known| known == "rust")) {
            languages.push("rust".into());
        }
        Ok(())
    }
}

/// A line of Cargo in JSON: what to show of it, and the program it tells of.
pub(crate) fn read_line(line: &str) -> (Option<String>, Option<BuiltProgram>) {
    let Ok(message) = serde_json::from_str::<Value>(line) else { return (Some(line.to_owned()), None) };
    let shown = message["message"]["rendered"].as_str().map(str::to_owned);
    let program = message["executable"].as_str().map(|path| BuiltProgram {
        path: path.into(),
        name: message["target"]["name"].as_str().unwrap_or_default().to_owned(),
        kinds: message["target"]["kind"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect(),
    });
    (shown, program)
}
